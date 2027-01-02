//! Layout-driven assembly: map detected [`Region`]s + text cells to a
//! [`DoclingDocument`], mirroring docling's page-assembly + reading-order.
//!
//! Overlapping detections are resolved greedily by score, each text cell is
//! assigned to its best-containing region, regions are ordered in reading order
//! (two-column aware), and each becomes a typed node by its layout label.

use docling_core::{
    CaptionParent, ListItemDclx, ListItemSplit, Node, PictureClass, PictureImage, Table,
};
#[cfg(any(feature = "ml", feature = "ocr-prep"))]
use image::RgbImage;

use crate::layout::Region;
use crate::pdfium_backend::{PdfPage, TextCell};

fn area(l: f32, t: f32, r: f32, b: f32) -> f32 {
    ((r - l).max(0.0)) * ((b - t).max(0.0))
}

/// Intersection area of two boxes.
fn inter(a: &Region, l: f32, t: f32, r: f32, b: f32) -> f32 {
    let il = a.l.max(l);
    let it = a.t.max(t);
    let ir = a.r.min(r);
    let ib = a.b.min(b);
    area(il, it, ir, ib)
}

/// Wrapper (structured-region) labels, ported from docling
/// `LayoutPostprocessor.WRAPPER_TYPES`: a region that *contains* other regions
/// and renders as a structured block (a table / table-of-contents index), not as
/// its own flat text.
fn is_wrapper(label: &str) -> bool {
    matches!(
        label,
        "table" | "document_index" | "form" | "key_value_region"
    )
}

/// Labels docling's table-structure (TableFormer) model runs on and that render
/// as a Markdown table: a plain `table` and a `document_index` (a table of
/// contents), which docling assembles as a `TableItem` too.
pub fn is_table_like(label: &str) -> bool {
    matches!(label, "table" | "document_index")
}

/// Greedily keep regions by descending score, dropping a region that is mostly
/// covered by an already-kept one (RT-DETR emits overlapping duplicates).
fn greedy(mut regions: Vec<Region>) -> Vec<Region> {
    regions.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Region> = Vec::new();
    for r in regions {
        let ra = area(r.l, r.t, r.r, r.b).max(1.0);
        let covered = kept.iter().any(|k| {
            let i = inter(&r, k.l, k.t, k.r, k.b);
            let ka = area(k.l, k.t, k.r, k.b).max(1.0);
            // drop if most of r is inside k, or they strongly mutually overlap
            i / ra > 0.7 || i / (ra + ka - i) > 0.5
        });
        if !covered {
            kept.push(r);
        }
    }
    kept
}

/// Resolve overlapping RT-DETR detections, ported from the bucket structure of
/// docling's `LayoutPostprocessor`: regular, picture and wrapper clusters live in
/// **separate** spatial indexes and are de-overlapped independently, so a
/// high-score picture never suppresses a lower-score table or table-of-contents
/// index (the redp5110 TOC that was otherwise replaced by a picture box). A
/// cross-type pass first drops a picture that nearly coincides with a table
/// (`_handle_cross_type_overlaps`), keeping the structured table.
/// docling's `_remove_overlapping_clusters("picture")`: same-label picture
/// detections whose boxes heavily overlap (IoU > 0.8, or either box > 80 %
/// contained in the other) form one group, and a single survivor is kept per
/// group. Survivor selection ports `_should_prefer_cluster` /
/// `_select_best_cluster_from_group` with the picture params
/// (`area_threshold` 2.0, `conf_threshold` 0.3): a candidate is rejected only
/// when a rival is both comparable in size (candidate ≤ 2× its area) and
/// clearly more confident (> 0.3); among the survivors the *larger* box wins
/// unless it is > 0.3 less confident. Net effect on the corpus: a figure the
/// detector proposes both whole and as its sub-panels (2206's four-thumbnail
/// Figure 1) collapses to the whole-figure box, exactly like docling.
pub fn dedup_pictures(regions: &mut Vec<Region>) {
    remove_overlapping_specials(regions, |l| l == "picture", 2.0, 0.3);
}

/// docling's `_remove_overlapping_clusters` for one special bucket (the
/// regions whose label satisfies `in_bucket`), with that bucket's
/// `OVERLAP_PARAMS`: picture (2.0, 0.3) — see [`dedup_pictures`] — or wrapper
/// (2.0, 0.2) for the table bucket in [`resolve`]. Regions outside the bucket
/// are untouched; a bucket member overlapping nothing is always kept.
fn remove_overlapping_specials(
    regions: &mut Vec<Region>,
    in_bucket: impl Fn(&str) -> bool,
    area_threshold: f32,
    conf_threshold: f32,
) {
    let idx: Vec<usize> = (0..regions.len())
        .filter(|&i| in_bucket(regions[i].label))
        .collect();
    if idx.len() < 2 {
        return;
    }
    // Union-find over the bucket.
    let mut parent: Vec<usize> = (0..idx.len()).collect();
    fn find(parent: &mut [usize], i: usize) -> usize {
        let mut root = i;
        while parent[root] != root {
            root = parent[root];
        }
        let mut cur = i;
        while parent[cur] != root {
            let next = parent[cur];
            parent[cur] = root;
            cur = next;
        }
        root
    }
    let boxed = |r: &Region| (r.l, r.t, r.r, r.b);
    for a in 0..idx.len() {
        for b in (a + 1)..idx.len() {
            let (ra, rb) = (&regions[idx[a]], &regions[idx[b]]);
            let (al, at, ar, ab_) = boxed(ra);
            let (bl, bt, br, bb) = boxed(rb);
            let ix = (ar.min(br) - al.max(bl)).max(0.0);
            let iy = (ab_.min(bb) - at.max(bt)).max(0.0);
            let inter = ix * iy;
            let aa = area(al, at, ar, ab_).max(f32::EPSILON);
            let ba = area(bl, bt, br, bb).max(f32::EPSILON);
            let iou = inter / (aa + ba - inter).max(f32::EPSILON);
            if iou > 0.8 || inter / aa > 0.8 || inter / ba > 0.8 {
                let (pa, pb) = (find(&mut parent, a), find(&mut parent, b));
                if pa != pb {
                    parent[pa] = pb;
                }
            }
        }
    }
    // Per group, run docling's pairwise preference + larger-wins selection.
    let mut groups: std::collections::HashMap<usize, Vec<usize>> = std::collections::HashMap::new();
    for i in 0..idx.len() {
        let root = find(&mut parent, i);
        groups.entry(root).or_default().push(i);
    }
    let mut drop = vec![false; regions.len()];
    for group in groups.values() {
        if group.len() < 2 {
            continue;
        }
        let area_of = |i: usize| {
            let r = &regions[idx[i]];
            area(r.l, r.t, r.r, r.b).max(f32::EPSILON)
        };
        let mut best: Option<usize> = None;
        for &cand in group {
            let passes = group.iter().all(|&other| {
                if other == cand {
                    return true;
                }
                let area_ratio = area_of(cand) / area_of(other);
                let conf_diff = regions[idx[other]].score - regions[idx[cand]].score;
                !(area_ratio <= area_threshold && conf_diff > conf_threshold)
            });
            if passes {
                best = Some(match best {
                    None => cand,
                    Some(cur) => {
                        if area_of(cand) > area_of(cur)
                            && regions[idx[cur]].score - regions[idx[cand]].score <= conf_threshold
                        {
                            cand
                        } else {
                            cur
                        }
                    }
                });
            }
        }
        // Every candidate rejected can't happen with docling's rule (rejection
        // needs a strictly better rival); guard with highest score anyway.
        let keep = best.unwrap_or_else(|| {
            *group
                .iter()
                .max_by(|&&a, &&b| regions[idx[a]].score.total_cmp(&regions[idx[b]].score))
                .expect("non-empty group")
        });
        for &i in group {
            if i != keep {
                drop[idx[i]] = true;
            }
        }
    }
    let mut keep_iter = drop.into_iter();
    regions.retain(|_| !keep_iter.next().expect("aligned"));
}

/// docling's `_remove_overlapping_clusters("regular")` for what [`greedy`]
/// leaves standing, run on OCR'd pages before the region-scoped OCR (found
/// with #471's synthetic scan: every line of the page came out twice).
///
/// `greedy` keeps regions by descending score and drops a candidate mostly
/// inside an already-kept one — so a *lower*-score block that contains
/// several higher-score line boxes (RT-DETR's favourite reading of a sparse
/// scanned page: every line, plus the paragraph) survives alongside them.
/// On a digital page that is harmless: [`fit_regions_to_cells`] hands each
/// text cell to one owner and drops the regions left empty. On a scanned
/// page the cells don't exist yet — they come from OCR of *each* region's
/// crop — so the block and its lines were each recognized, and the block,
/// which then owned both cell sets, read every line twice.
///
/// Upstream never has this problem because its OCR runs over the bitmap
/// before layout postprocessing and each cell is assigned once; the
/// postprocessor's regular pass then groups clusters that overlap (IoU > 0.8,
/// or either > 80 % contained in the other) with a union-find, keeps one
/// survivor per group via `_should_prefer_cluster` /
/// `_select_best_cluster_from_group` (`area_threshold` 1.3, `conf_threshold`
/// 0.05; a LIST_ITEM beats a same-sized TEXT, a CODE box beats what it
/// contains) and merges the losers' cells into it, whose box is then fitted
/// to those cells. The equivalent for region-scoped OCR: one survivor per
/// group, keeping its label and score, with the group's **union** box so the
/// single crop still covers every merged line. Pictures and wrappers are not
/// regulars and are left alone ([`dedup_pictures`], [`resolve`]).
pub fn merge_overlapping_regulars(regions: &mut Vec<Region>) {
    let idx: Vec<usize> = (0..regions.len())
        .filter(|&i| regions[i].label != "picture" && !is_wrapper(regions[i].label))
        .collect();
    if idx.len() < 2 {
        return;
    }
    let mut parent: Vec<usize> = (0..idx.len()).collect();
    fn find(parent: &mut [usize], i: usize) -> usize {
        let mut root = i;
        while parent[root] != root {
            root = parent[root];
        }
        let mut cur = i;
        while parent[cur] != root {
            let next = parent[cur];
            parent[cur] = root;
            cur = next;
        }
        root
    }
    for a in 0..idx.len() {
        for b in (a + 1)..idx.len() {
            let (ra, rb) = (&regions[idx[a]], &regions[idx[b]]);
            let i = inter(ra, rb.l, rb.t, rb.r, rb.b);
            let aa = area(ra.l, ra.t, ra.r, ra.b).max(f32::EPSILON);
            let ba = area(rb.l, rb.t, rb.r, rb.b).max(f32::EPSILON);
            if i / (aa + ba - i).max(f32::EPSILON) > 0.8 || i / aa > 0.8 || i / ba > 0.8 {
                let (pa, pb) = (find(&mut parent, a), find(&mut parent, b));
                if pa != pb {
                    parent[pa] = pb;
                }
            }
        }
    }
    let mut groups: std::collections::BTreeMap<usize, Vec<usize>> =
        std::collections::BTreeMap::new();
    for i in 0..idx.len() {
        let root = find(&mut parent, i);
        groups.entry(root).or_default().push(i);
    }
    const AREA_THRESHOLD: f32 = 1.3;
    const CONF_THRESHOLD: f32 = 0.05;
    let area_of = |i: usize| {
        let r = &regions[idx[i]];
        area(r.l, r.t, r.r, r.b).max(f32::EPSILON)
    };
    // `_should_prefer_cluster(candidate, other)` with the regular params.
    let prefer = |cand: usize, other: usize| -> bool {
        let (c, o) = (&regions[idx[cand]], &regions[idx[other]]);
        let area_ratio = area_of(cand) / area_of(other);
        if c.label == "list_item" && o.label == "text" && (1.0 - area_ratio).abs() < 0.2 {
            return true;
        }
        if c.label == "code" && inter(o, c.l, c.t, c.r, c.b) / area_of(other) > 0.8 {
            return true;
        }
        !(area_ratio <= AREA_THRESHOLD && o.score - c.score > CONF_THRESHOLD)
    };
    let mut drop = vec![false; regions.len()];
    let mut unions: Vec<(usize, (f32, f32, f32, f32))> = Vec::new();
    for group in groups.values() {
        if group.len() < 2 {
            continue;
        }
        let mut best: Option<usize> = None;
        for &cand in group {
            if group
                .iter()
                .all(|&other| other == cand || prefer(cand, other))
            {
                best = Some(match best {
                    None => cand,
                    Some(cur)
                        if area_of(cand) > area_of(cur)
                            && regions[idx[cur]].score - regions[idx[cand]].score
                                <= CONF_THRESHOLD =>
                    {
                        cand
                    }
                    Some(cur) => cur,
                });
            }
        }
        // docling falls back to the group's first cluster; the highest score
        // is the deterministic equivalent for a set with no insertion order.
        let keep = best.unwrap_or_else(|| {
            *group
                .iter()
                .max_by(|&&a, &&b| regions[idx[a]].score.total_cmp(&regions[idx[b]].score))
                .expect("non-empty group")
        });
        let mut u = (
            f32::INFINITY,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
        );
        for &i in group {
            let r = &regions[idx[i]];
            u = (u.0.min(r.l), u.1.min(r.t), u.2.max(r.r), u.3.max(r.b));
            if i != keep {
                drop[idx[i]] = true;
            }
        }
        unions.push((idx[keep], u));
    }
    for (i, (l, t, r, b)) in unions {
        let k = &mut regions[i];
        (k.l, k.t, k.r, k.b) = (l, t, r, b);
    }
    let mut keep_iter = drop.into_iter();
    regions.retain(|_| !keep_iter.next().expect("aligned"));
}

/// `intersection_over_union` of two regions.
fn iou(a: &Region, b: &Region) -> f32 {
    let i = inter(a, b.l, b.t, b.r, b.b);
    let u = area(a.l, a.t, a.r, a.b) + area(b.l, b.t, b.r, b.b) - i;
    if u > 0.0 {
        i / u
    } else {
        0.0
    }
}

/// docling's `_resolve_coincident_pairs` (#4059, 2.122): for every (loser,
/// winner) pair at a near-identical box (IoU > 0.8) whose confidences are
/// within 0.1 (`loser.score - winner.score < 0.1`), the loser label is dropped
/// so the label with the richer downstream semantic survives. Nothing else —
/// containment, area — is considered; a clearly more confident loser stays.
fn coincident_losers(regions: &[Region], losers: &[usize], winners: &[usize]) -> Vec<usize> {
    let mut out = Vec::new();
    for &li in losers {
        for &wi in winners {
            if iou(&regions[li], &regions[wi]) > 0.8 && regions[li].score - regions[wi].score < 0.1
            {
                out.push(li);
                break;
            }
        }
    }
    out
}

/// docling's `_handle_cross_type_overlaps` (2.122/2.123 shape): the layout
/// model can emit one grounded region under several labels, and the picture /
/// table / container buckets are de-overlapped independently, so such a region
/// survives twice. Elect a winner for the near-identical pairs:
///
/// | pair                                  | loser     | winner              |
/// |---------------------------------------|-----------|---------------------|
/// | TABLE vs DOCUMENT_INDEX               | table     | document_index      |
/// | PICTURE vs TABLE / DOCUMENT_INDEX     | picture   | the table-like      |
/// | FORM / KEY_VALUE_REGION vs *surviving* TABLE / DOCUMENT_INDEX / PICTURE | container | structured element |
///
/// IoU (not containment) so a genuine small figure inside a large table region
/// is not removed; the confidence tolerance keeps a clearly more confident
/// loser (an earlier port dropped every coincident picture regardless).
fn handle_cross_type_overlaps(regions: Vec<Region>) -> Vec<Region> {
    let by = |pred: &dyn Fn(&str) -> bool| -> Vec<usize> {
        (0..regions.len())
            .filter(|&i| pred(regions[i].label))
            .collect()
    };
    let tables = by(&|l| l == "table");
    let doc_indices = by(&|l| l == "document_index");
    let pictures = by(&|l| l == "picture");
    let containers = by(&|l| matches!(l, "form" | "key_value_region"));
    let mut drop = vec![false; regions.len()];
    for i in coincident_losers(&regions, &tables, &doc_indices) {
        drop[i] = true;
    }
    let table_like: Vec<usize> = tables.iter().chain(&doc_indices).copied().collect();
    for i in coincident_losers(&regions, &pictures, &table_like) {
        drop[i] = true;
    }
    let structured: Vec<usize> = table_like
        .iter()
        .chain(&pictures)
        .copied()
        .filter(|&i| !drop[i])
        .collect();
    for i in coincident_losers(&regions, &containers, &structured) {
        drop[i] = true;
    }
    let mut drop = drop.into_iter();
    let mut regions = regions;
    regions.retain(|_| !drop.next().expect("aligned"));
    regions
}

pub fn resolve(regions: Vec<Region>) -> Vec<Region> {
    // The containers are de-overlapped before the cross-type pass, as docling
    // orders it (`_process_special_clusters`): of a form proposed both around
    // a table and around the whole form holding it, the bucket's survivor is
    // elected first, and only then dropped if it coincides with the table.
    let (mut containers, mut regions): (Vec<Region>, Vec<Region>) = regions
        .into_iter()
        .partition(|r| is_container_label(r.label));
    remove_overlapping_specials(&mut containers, |_| true, 2.0, 0.2);
    regions.extend(containers);
    let regions = handle_cross_type_overlaps(regions);
    // De-overlap each bucket on its own.
    let pictures = greedy(
        regions
            .iter()
            .filter(|r| r.label == "picture")
            .cloned()
            .collect(),
    );
    // Tables and containers are separate buckets since docling 2.123
    // (`TABLE_TYPES` vs `CONTAINER_TYPES`, docling#4064): a form drawn around a
    // table no longer competes with it for survival — the table nests inside
    // the container instead (`order_with_containers`).
    let mut tables = greedy(
        regions
            .iter()
            .filter(|r| is_table_like(r.label))
            .cloned()
            .collect(),
    );
    // `greedy` only drops a table mostly inside a *more* confident one, so a
    // low-score whole-page table proposed over the column tables it contains
    // (a two-column glossary page: 0.53 over 0.71/0.67/0.66) survived next to them and every
    // cell was emitted twice. docling's `_remove_overlapping_clusters(tables,
    // "wrapper")` groups tables whose boxes overlap (IoU > 0.8, or either one
    // > 80 % inside the other) and keeps one per group: run it on what
    // `greedy` leaves, like `merge_overlapping_regulars` does for regulars.
    remove_overlapping_specials(&mut tables, |_| true, 2.0, 0.2);
    // The containers were de-overlapped above with docling's own rule
    // (`_remove_overlapping_clusters(container_clusters, "wrapper")`: of
    // forms overlapping by IoU > 0.8 or > 80 % containment one survives,
    // the larger unless clearly less confident), not `greedy`'s, which kept
    // the most confident — a form nested in the one upstream keeps. Unseen
    // while the containers only ordered their children; since they are
    // written as groups (#1233) it split upstream's one `form_area` in two.
    let containers: Vec<Region> = regions
        .iter()
        .filter(|r| is_container_label(r.label))
        .cloned()
        .collect();
    let mut kept = greedy(
        regions
            .iter()
            .filter(|r| r.label != "picture" && !is_wrapper(r.label))
            .cloned()
            .collect(),
    );
    dedup_nested_code(&mut kept);
    kept.extend(pictures);
    kept.extend(tables);
    kept.extend(containers);
    kept
}

/// Drop a regular region that is >80% contained in a surviving special region we
/// render **as a single unit** — a table/table-of-contents index — ported from
/// docling's "Remove regular clusters that are included in wrappers" step: the
/// special absorbs it as a child (a table cell), so it must not also be emitted
/// as its own paragraph/list-item. This stops the survey list-items from
/// appearing both inside the detected table and again as bullets
/// (`table_mislabeled_as_picture`).
///
/// `picture` regions are **not** in the swallow set: docling keeps a picture's
/// contained clusters as the `PictureItem`'s *children* in the document JSON
/// (`_set_cluster_children`, `ReadingOrderModel._add_child_elements`), while
/// its `MarkdownPictureSerializer` prints only the caption and the image — the
/// children never reach the Markdown (verified against the corpus groundtruth:
/// `amt_handbook`'s in-figure callout labels are absent). So the regulars
/// inside a picture stay in the region list, claim their cells and are fitted
/// like any regular, and [`assemble_page`] lifts them out of the page's
/// reading order into a [`Node::PictureChildren`] after their picture (see
/// [`picture_parents`]). A line only partially under a figure box (straddling
/// its border, ≤80 % contained) is no picture's child and is emitted, as
/// docling emits it (#165).
///
/// `form` / `key_value_region` wrappers are deliberately **excluded**: this
/// pipeline does not render them as a structured block (they are skipped), so
/// their textual content comes precisely from the contained regular regions —
/// A `page_footer` that is really the body of the last heading on the page
/// becomes `text`.
///
/// The layout model labels the bottom margin by position as much as by
/// content: a one-line paragraph that happens to sit where a running footer
/// would — a CV's `Languages` line under its `## Languages` heading, the last
/// entry of a section that runs to the page edge — comes back as
/// `page_footer` (0.88 against 0.49 for `text` on the reporting file, with
/// the fp32 model and either renderer alike), and Markdown drops furniture,
/// so the document loses real content while the JSON keeps it under the
/// wrong label. docling fails the same way. Deliberate deviation, gated so a
/// real footer keeps its label: the nearest `section_header` above the footer
/// must overlap it horizontally, end within 2.5 footer heights of its top,
/// and be the **last body element** of its column — no other non-furniture
/// region starts at or below the heading's bottom edge over the same span —
/// and the footer must be a line of text, not a page number: at least 40 %
/// of the page width. A running footer never follows a heading that has no
/// body of its own, so the combination is the misread heading body.
pub fn reclaim_heading_body_footers(regions: &mut [Region], page_w: f32) {
    let n = regions.len();
    let overlap_x = |a: &Region, b: &Region| a.r.min(b.r) - a.l.max(b.l) > 0.0;
    for fi in 0..n {
        let f = regions[fi].clone();
        if f.label != "page_footer" || f.r - f.l < 0.4 * page_w {
            continue;
        }
        let fh = (f.b - f.t).max(1.0);
        // The nearest heading above the footer, over the footer's span.
        let heading = (0..n)
            .filter(|&j| {
                let h = &regions[j];
                j != fi && h.label == "section_header" && h.b <= f.t + 0.5 * fh && overlap_x(h, &f)
            })
            .min_by(|&a, &b| regions[b].b.total_cmp(&regions[a].b));
        let Some(hi) = heading else {
            continue;
        };
        let h = regions[hi].clone();
        if f.t - h.b > 2.5 * fh {
            continue;
        }
        // The heading must have no body of its own: nothing but the footer
        // starts at or below its bottom edge over the heading's or footer's
        // span (a heading whose paragraph follows is not this case, and a
        // heading with the footer far below it was filtered above).
        let has_body = (0..n).any(|j| {
            let r = &regions[j];
            j != fi
                && j != hi
                && !matches!(r.label, "page_footer" | "page_header")
                && r.t >= h.b - 0.5 * fh
                && (overlap_x(r, &h) || overlap_x(r, &f))
        });
        if has_body {
            continue;
        }
        regions[fi].label = "text";
    }
}

/// dropping those would erase the page (e.g. `right_to_left_03`'s form-heavy
/// pages). Runs *after* [`drop_false_pictures`] so a phantom picture can't
/// swallow real text on its way out.
pub fn drop_contained_regulars(regions: &mut Vec<Region>) {
    let specials: Vec<(f32, f32, f32, f32)> = regions
        .iter()
        .filter(|r| is_table_like(r.label))
        .map(|r| (r.l, r.t, r.r, r.b))
        .collect();
    if specials.is_empty() {
        return;
    }
    regions.retain(|r| {
        if r.label == "picture" || is_wrapper(r.label) {
            return true;
        }
        let ra = area(r.l, r.t, r.r, r.b).max(1.0);
        !specials
            .iter()
            .any(|&(l, t, rr, b)| inter(r, l, t, rr, b) / ra > 0.8)
    });
}

/// Whether any non-blank text cell touches the table box — docling#5538's
/// test, made conservative. Upstream skips TableFormer for a table whose
/// box yields no tokens when cell matching is on (its words, else the
/// cluster's own cells) and emits the empty table with its text kept as
/// children. The port already prints such a table empty (no word lands in
/// the predicted grid, see the `"table"` arm of the assembly); skipping
/// the decode only when *no* word or line cell overlaps the box at all
/// keeps that output byte-identical — a box some text only grazes still
/// decodes, as before — and saves the decode on the empty ones.
pub fn table_box_has_text(region: &Region, cell_sets: &[&[TextCell]]) -> bool {
    cell_sets.iter().flat_map(|cells| cells.iter()).any(|c| {
        !c.text.trim().is_empty()
            && c.r.min(region.r) > c.l.max(region.l)
            && c.b.min(region.b) > c.t.max(region.t)
    })
}

/// Drop layout `table` / `document_index` regions. docling 2.150 with
/// `do_table_structure=False` still emits an empty table
/// (`PageAssembleModel`, `text=""`, no cells). This port drops the region
/// instead and keeps the words as text — a deliberate divergence. The
/// geometric grid is the other case, TableFormer requested and its files
/// missing, and that path keeps the regions.
pub fn release_unstructured_tables(regions: &mut Vec<Region>) {
    regions.retain(|r| !is_table_like(r.label));
}

/// [`release_unstructured_tables`] once OCR has read the page: drop the table
/// regions, give their words — which nothing claims any more — orphan text
/// regions, and re-run the containment drop. On a digital page the words are
/// the text layer's; on a scan, the `ocr_table_words` crops OCR made while
/// the table regions still existed. Releasing before that crop loses a scan's
/// table text when the text detector model is absent.
pub fn release_unstructured_tables_after_ocr(regions: &mut Vec<Region>, cells: &[TextCell]) {
    if !regions.iter().any(|r| is_table_like(r.label)) {
        return;
    }
    release_unstructured_tables(regions);
    add_orphan_regions(regions, cells);
    drop_contained_regulars(regions);
}

/// docling's `_set_cluster_children` for pictures: a regular region (one that
/// claims cells) whose box is > 80 % inside a picture's box
/// (`intersection_over_self`) is that picture's child — not a page element
/// (it leaves the reading order and the layout score), but an item under the
/// `PictureItem` in the JSON. Returns, per region, the index of its parent
/// picture: the smallest containing one when pictures nest (upstream would
/// attach it to each).
pub fn picture_parents(regions: &[Region]) -> Vec<Option<usize>> {
    regions
        .iter()
        .map(|r| {
            if !claims_cells(r) {
                return None;
            }
            let ra = area(r.l, r.t, r.r, r.b).max(1.0);
            regions
                .iter()
                .enumerate()
                .filter(|(_, p)| p.label == "picture" && inter(r, p.l, p.t, p.r, p.b) / ra > 0.8)
                .min_by(|(_, a), (_, b)| {
                    area(a.l, a.t, a.r, a.b).total_cmp(&area(b.l, b.t, b.r, b.b))
                })
                .map(|(i, _)| i)
        })
        .collect()
}

/// True for a bare, single-token source-code language label (`XML`, `C#`, `JSON`,
/// `bash`, …) — the little header the docs render above a code block. Matched
/// case-insensitively; anything with whitespace or longer than a token is out.
fn is_code_language(t: &str) -> bool {
    let t = t.trim();
    if t.is_empty() || t.chars().any(char::is_whitespace) || t.chars().count() > 12 {
        return false;
    }
    const LANGS: &[&str] = &[
        "xml",
        "html",
        "xhtml",
        "json",
        "jsonc",
        "yaml",
        "yml",
        "toml",
        "ini",
        "c#",
        "csharp",
        "f#",
        "fsharp",
        "vb",
        "c",
        "c++",
        "cpp",
        "java",
        "kotlin",
        "scala",
        "go",
        "golang",
        "rust",
        "swift",
        "javascript",
        "js",
        "typescript",
        "ts",
        "jsx",
        "tsx",
        "python",
        "py",
        "ruby",
        "rb",
        "php",
        "perl",
        "lua",
        "r",
        "dart",
        "bash",
        "sh",
        "shell",
        "powershell",
        "zsh",
        "batch",
        "cmd",
        "sql",
        "tsql",
        "plsql",
        "graphql",
        "dockerfile",
        "makefile",
        "css",
        "scss",
        "sass",
        "less",
        "markdown",
        "md",
        "tex",
        "latex",
        "diff",
        "proto",
        "razor",
        "cshtml",
        "xaml",
        "aspx",
        "http",
    ];
    let lower = t.to_ascii_lowercase();
    LANGS.contains(&lower.as_str())
}

/// Mark the region indices that are a code block's **language label** — a bare
/// `XML`/`C#`/… token sitting directly above a `code` region — so they are consumed
/// rather than emitted as their own stray paragraph/heading. The label may also be
/// captured inside a wider code box (rendered as the fence's first line); dropping
/// the standalone copy just removes the duplicate.
fn code_language_labels(regions: &[Region], cells: &[TextCell]) -> Vec<bool> {
    let mut drop = vec![false; regions.len()];
    for (i, r) in regions.iter().enumerate() {
        if matches!(r.label, "code" | "picture" | "table") {
            continue;
        }
        if !is_code_language(&region_text(r, cells)) {
            continue;
        }
        // The label sits just above the code (a blank line's gap) or is swallowed
        // into the top of a wider code box; either way it is that block's label.
        // The window is generous because the label's own font is small, so a
        // one-line gap is several times its height.
        let line_h = (r.b - r.t).abs().max(1.0);
        let window = (line_h * 4.0).max(28.0);
        let labels_code = regions.iter().enumerate().any(|(j, c)| {
            if j == i || c.label != "code" {
                return false;
            }
            let gap = c.t - r.b; // >0 when the code is below the label
            let h_overlap = (r.r.min(c.r) - r.l.max(c.l)).max(0.0);
            gap > -line_h * 3.0 && gap < window && h_overlap > 0.0
        });
        if labels_code {
            drop[i] = true;
        }
    }
    drop
}

/// Collapse `code` regions where one is nested inside another, keeping the larger.
///
/// RT-DETR sometimes emits a tight code box *and* a wider near-duplicate that also
/// captures the block's language label (`XML`, `C#`, …). When the tight box scores
/// higher it is kept first, and the wider container — not "mostly inside" the tight
/// box — survives [`resolve`]'s greedy pass, so the block is emitted twice. Keeping
/// the **larger** box (rather than dropping it) collapses the pair without leaking
/// the container's extra cells back out as orphan text, since the larger box still
/// covers every cell. Restricted to `code` so genuinely distinct nested regions of
/// other kinds are untouched.
fn dedup_nested_code(kept: &mut Vec<Region>) {
    let mut drop = vec![false; kept.len()];
    for i in 0..kept.len() {
        if kept[i].label != "code" {
            continue;
        }
        let ai = area(kept[i].l, kept[i].t, kept[i].r, kept[i].b).max(1.0);
        for j in 0..kept.len() {
            if i == j || drop[j] || kept[j].label != "code" {
                continue;
            }
            let aj = area(kept[j].l, kept[j].t, kept[j].r, kept[j].b).max(1.0);
            // Drop i when it is mostly inside a strictly larger code box j.
            let overlap = inter(&kept[i], kept[j].l, kept[j].t, kept[j].r, kept[j].b);
            if aj > ai && overlap / ai > 0.7 {
                drop[i] = true;
                break;
            }
        }
    }
    let mut keep = drop.iter();
    kept.retain(|_| !*keep.next().unwrap());
}

/// Fraction of the page's non-empty text cells that some detected region
/// claims (>0.2 intersection-over-self, docling's assignment rule). 1.0 for a
/// page without text cells.
///
/// The int8-layout guard keys off this: a dense digital page whose detections
/// cover almost none of its text is the signature of quantized confidences
/// flipping under the 0.5 label thresholds on this CPU's kernels — not of a
/// genuinely empty layout — and is worth re-running on the fp32 graph.
pub fn layout_cell_coverage(regions: &[Region], cells: &[TextCell]) -> f32 {
    let mut total = 0usize;
    let mut covered = 0usize;
    for c in cells {
        if c.text.trim().is_empty() {
            continue;
        }
        total += 1;
        let ca = area(c.l, c.t, c.r, c.b).max(1.0);
        if regions
            .iter()
            .any(|r| inter(r, c.l, c.t, c.r, c.b) / ca > 0.2)
        {
            covered += 1;
        }
    }
    if total == 0 {
        1.0
    } else {
        covered as f32 / total as f32
    }
}

/// Text cells a page's detections bury inside pictures: `(silenced,
/// silenced_numeric, numeric)`. A cell is silenced when it lies mostly (> 0.5
/// of its area) inside a `picture` and inside no `table` / `document_index`
/// region — a picture's text is its silent children and never reaches the
/// Markdown, while a table nested in a picture still exports. Numeric cells
/// (a digit, and nothing but digits, separators and currency / percent
/// signs) are counted apart; `numeric` is the page's total of them. Pictures
/// covering > 90 % of the page don't count — [`drop_full_page_pictures`]
/// removes them anyway.
///
///
/// Only *table-like* pictures count: ones holding a `table` proposal from
/// `raw` (the unthresholded detections, score ≥ 0.3) that lies > 80 % inside
/// them — the model hesitated between the two labels. A chart's tick labels
/// are numeric too, but nothing proposes a table over a chart, so those pages
/// never pay for the retry.
///
/// The second int8-layout guard keys off this (#1370): a spreadsheet printed
/// to PDF — filled blocks, no rules, a value column standing apart — sits on
/// the picture/table boundary, and the quantized graph's confidences tip
/// its tables under the 0.5 threshold while pictures over the same blocks
/// survive, so every figure on the page vanished behind `<!-- image -->`.
/// The fp32 graph (docling's own model) keeps the tables there.
pub fn picture_silenced_cells(
    regions: &[Region],
    raw: &[Region],
    cells: &[TextCell],
    page_w: f32,
    page_h: f32,
) -> (usize, usize, usize) {
    let page_area = (page_w * page_h).max(1.0);
    let table_like = |p: &Region| {
        raw.iter().any(|t| {
            t.label == "table"
                && t.score >= 0.3
                && inter(p, t.l, t.t, t.r, t.b) / area(t.l, t.t, t.r, t.b).max(1.0) > 0.8
        })
    };
    let pictures: Vec<&Region> = regions
        .iter()
        .filter(|r| {
            r.label == "picture" && area(r.l, r.t, r.r, r.b) / page_area <= 0.90 && table_like(r)
        })
        .collect();
    let inside = |label: &dyn Fn(&str) -> bool, c: &TextCell| {
        let ca = area(c.l, c.t, c.r, c.b).max(1.0);
        let hit = |r: &Region| inter(r, c.l, c.t, c.r, c.b) / ca > 0.5;
        if label("picture") {
            pictures.iter().any(|r| hit(r))
        } else {
            regions.iter().any(|r| label(r.label) && hit(r))
        }
    };
    let (mut silenced, mut silenced_numeric, mut numeric) = (0, 0, 0);
    for c in cells {
        let t = c.text.trim();
        if t.is_empty() {
            continue;
        }
        let is_numeric = t.chars().any(|ch| ch.is_ascii_digit())
            && t.chars()
                .all(|ch| ch.is_ascii_digit() || " .,'()%+-–$€£¥".contains(ch) || ch == '\u{a0}');
        numeric += usize::from(is_numeric);
        if inside(&|l| l == "picture", c)
            && !inside(&|l| matches!(l, "table" | "document_index"), c)
        {
            silenced += 1;
            silenced_numeric += usize::from(is_numeric);
        }
    }
    (silenced, silenced_numeric, numeric)
}

/// Whether a run reads as a note call: a number or reference mark
/// (`1`, `12`, `*`, `†`, `¹`), or a short bracketed note (`(Anm. 1)`, `[3]`).
/// Geometry alone is not enough: a figure's labels come in every size, and
/// moving a smaller word behind the larger one beside it scrambled the
/// figure text (`The Law will will never perfect be`, the OTSL rows run
/// together) — the PDF snapshots of three figures.
fn looks_like_note_call(text: &str) -> bool {
    let t = text.trim();
    let n = t.chars().count();
    if n == 0 || n > 16 {
        return false;
    }
    let mark = |c: char| c.is_ascii_digit() || "*†‡§¶#,⁰¹²³⁴⁵⁶⁷⁸⁹".contains(c);
    // `1,2` is two calls; a lone comma is punctuation.
    (t.chars().all(mark) && t.chars().any(|c| c != ','))
        || matches!(
            (t.chars().next(), t.chars().last()),
            (Some('('), Some(')')) | (Some('['), Some(']'))
        )
}

/// Does `note` — a small run raised above its line (a footnote call, `(Anm. 1)`)
/// — sit at the right end of `host`'s line?
fn is_note_of(note: &TextCell, host: &TextCell) -> bool {
    if !looks_like_note_call(&note.text) {
        return false;
    }
    let (nt, nb) = (note.t.min(note.b), note.t.max(note.b));
    let (ht, hb) = (host.t.min(host.b), host.t.max(host.b));
    let (nh, hh) = ((nb - nt).max(1.0), (hb - ht).max(1.0));
    nh <= 0.8 * hh
        && nb.min(hb) - nt.max(ht) >= 0.5 * nh
        && note.l >= host.r - 0.5 * hh
        && note.l <= host.r + hh
}

/// Reading order of the orphan cells `sorted` by (top, left), with a raised
/// note moved behind its host line (#923). The note's top edge is above the
/// host's, so the plain sort emitted `(Anm. 1)` ahead of the line it ends
/// (`…besteht.` is the end of the line starting `und die Belegschaft`). The
/// flags mark the cells that were moved, for the same-line merge below.
fn place_raised_notes(sorted: Vec<&TextCell>) -> (Vec<&TextCell>, Vec<bool>) {
    let n = sorted.len();
    let mut out: Vec<&TextCell> = Vec::with_capacity(n);
    let mut flags: Vec<bool> = Vec::with_capacity(n);
    let mut held: Vec<&TextCell> = Vec::new();
    for (i, &c) in sorted.iter().enumerate() {
        // Release a held note the scan has passed without finding its host.
        let mut k = 0;
        while k < held.len() {
            if c.t >= held[k].t.max(held[k].b) {
                out.push(held.remove(k));
                flags.push(false);
            } else {
                k += 1;
            }
        }
        // A cell with a host line ahead of it (starting within its own band)
        // waits for that host.
        let waits = sorted[i + 1..]
            .iter()
            .take_while(|h| h.t < c.t.max(c.b))
            .any(|h| is_note_of(c, h));
        if waits {
            held.push(c);
            continue;
        }
        out.push(c);
        flags.push(false);
        let mut k = 0;
        while k < held.len() {
            if is_note_of(held[k], c) {
                out.push(held.remove(k));
                flags.push(true);
            } else {
                k += 1;
            }
        }
    }
    for c in held {
        out.push(c);
        flags.push(false);
    }
    (out, flags)
}

/// Append `text` regions for cells the layout left uncovered ("orphan cells"),
/// the way docling's `LayoutPostprocessor` does (`create_orphan_clusters`): any
/// non-empty cell that no kept region covers (>50% of the cell's area) becomes a
/// text region of its own, so text the detector missed (a stray `.`, a small
/// label) is still emitted instead of silently dropped. Adjacent orphan cells on a
/// line are merged so a missed paragraph doesn't shatter into one block per line.
pub fn add_orphan_regions(regions: &mut Vec<Region>, cells: &[TextCell]) {
    // docling assigns each cell to its single best-overlapping cluster at
    // intersection-over-self > 0.2 and serializes exactly the assigned cells —
    // and since [`region_texts_exclusive`] now emits under that very rule, the
    // claim test here matches it: any cell over 0.2 will actually render in
    // its best region, everything else becomes an orphan. Completeness by
    // construction, with no (0.2, 0.5] hole (the old > 0.5 serializer needed
    // the claim test raised to > 0.5 to keep right_to_left_03's `20300` from
    // vanishing; the exclusive port closes that structurally).
    //
    // Only *regular* clusters claim cells: docling's `_find_unassigned_cells`
    // walks `regular_clusters` alone, so a cell under a `picture` or a wrapper
    // (`table`/`document_index`/`form`/`key_value_region`) that no regular
    // cluster covers still becomes an orphan text cluster (#165). The orphans
    // that end up *fully* inside the special are re-dropped by
    // [`drop_contained_regulars`] (docling's Markdown drops them the same way
    // — a picture's children never reach its `MarkdownPictureSerializer`
    // output, a table's text renders through the reconstructed grid). The
    // observable fix is the border-straddlers: a line only partially under a
    // figure box used to lose its cells to the picture's 0.2 claim and vanish
    // — now it forms an orphan region and is emitted, as docling does.
    let assigned = |c: &TextCell| {
        let ca = area(c.l, c.t, c.r, c.b).max(1.0);
        regions
            .iter()
            .filter(|r| r.label != "picture" && !is_wrapper(r.label))
            .any(|r| inter(r, c.l, c.t, c.r, c.b) / ca > 0.2)
    };
    // Collect orphan cells (non-empty, unassigned), in page order.
    let mut orphans: Vec<&TextCell> = cells
        .iter()
        .filter(|c| !c.text.trim().is_empty() && !assigned(c))
        .collect();
    if orphans.is_empty() {
        return;
    }
    orphans.sort_by(|a, b| a.t.total_cmp(&b.t).then(a.l.total_cmp(&b.l)));
    let (orphans, notes) = place_raised_notes(orphans);
    // Merge cells that sit on the same line and nearly touch into one region, so a
    // dropped multi-word line stays one block (docling's refinement merges these).
    let mut merged: Vec<Region> = Vec::new();
    for (k, c) in orphans.into_iter().enumerate() {
        let mut h = (c.b - c.t).abs().max(1.0);
        if let Some(last) = merged.last_mut() {
            // A raised note is judged by its host line's height, not its own.
            if notes[k] {
                h = h.max((last.b - last.t).abs());
            }
            let same_line = (last.t - c.t).abs() < h * 0.5;
            let touching = c.l <= last.r + h && c.l >= last.l - h;
            // Both tolerances scale with the cell's own height, so a run set
            // vertically (the arXiv stamp up the margin, #528 — a cell a few
            // points wide and hundreds tall) would read as "on the line" of
            // whatever precedes it and glue a whole column into one region.
            // Lines of one row differ by a drop cap's few multiples at most.
            let lh = (last.b - last.t).abs().max(1.0);
            let comparable = h <= 4.0 * lh && lh <= 4.0 * h;
            if same_line && touching && comparable {
                last.l = last.l.min(c.l);
                last.r = last.r.max(c.r);
                last.t = last.t.min(c.t);
                last.b = last.b.max(c.b);
                continue;
            }
        }
        merged.push(Region {
            label: "text",
            score: 0.0,
            l: c.l,
            t: c.t,
            r: c.r,
            b: c.b,
        });
    }
    regions.extend(merged);
}

/// Demote a `picture` region that is really a **text panel** — a paragraph block
/// the layout model boxed as a figure because it is typeset on a colored
/// background (terms-and-conditions callouts, quote boxes) — into ordinary
/// `text` regions, one per paragraph, so its words are read instead of shipped
/// as pixels. docling loses this text the same way (cells assigned to a picture
/// cluster are never serialized); this is a deliberate improvement, not parity.
///
/// The gate is conservative so a genuine figure keeps its crop: the region must
/// contain at least three text lines whose median width spans most of the panel
/// (axis labels and chat bubbles are narrow and varied) and whose cells cover a
/// substantial fraction of its area (a photo or chart with sparse labels does
/// not). Paragraph boundaries are re-derived from the line pitch: a vertical gap
/// clearly larger than the panel's own leading starts a new `text` region, so
/// the panel doesn't collapse into one giant paragraph.
///
/// Works on any cell source — the digital text layer or OCR lines recognized
/// from the picture crop — so the native and browser paths, with or without
/// force-OCR, demote identically.
pub fn recover_text_panels(regions: &mut Vec<Region>, cells: &[TextCell]) {
    // A *captioned* picture is a genuine figure whatever it contains — the
    // corpus is full of document screenshots ("Figure 3: …" above a page
    // image) that are exactly as dense and wide as a text panel. Only an
    // uncaptioned picture is a demotion candidate.
    let captioned: Vec<bool> = regions
        .iter()
        .map(|r| {
            r.label == "picture"
                && regions.iter().any(|c| {
                    c.label == "caption" && c.r.min(r.r) - c.l.max(r.l) > 0.0 && {
                        let gap = if c.t >= r.b {
                            c.t - r.b
                        } else if r.t >= c.b {
                            r.t - c.b
                        } else {
                            f32::MAX // vertically overlapping: not a caption
                        };
                        gap <= 25.0
                    }
                })
        })
        .collect();
    let mut out: Vec<Region> = Vec::with_capacity(regions.len());
    // Synthesized paragraphs and the demoted panels' boxes are kept separate
    // from `out` until the end: the dedup filter below must not confuse a
    // paragraph we just built with a pre-existing region inside the panel.
    let mut demoted_paras: Vec<Region> = Vec::new();
    let mut demoted_boxes: Vec<(f32, f32, f32, f32)> = Vec::new();
    for (i, r) in regions.drain(..).enumerate() {
        if r.label != "picture" || captioned[i] {
            out.push(r);
            continue;
        }
        let inside: Vec<&TextCell> = cells
            .iter()
            .filter(|c| {
                !c.text.trim().is_empty() && {
                    let ca = area(c.l, c.t, c.r, c.b).max(1.0);
                    inter(&r, c.l, c.t, c.r, c.b) / ca > 0.5
                }
            })
            .collect();
        // Group the contained cells into lines by vertical overlap (the same
        // rule region_text orders by), tracking each line's union box.
        let mut lines: Vec<(f32, f32, f32, f32)> = Vec::new(); // (t, b, l, r)
        for c in &inside {
            let (ct, cb) = (c.t.min(c.b), c.t.max(c.b));
            match lines.iter_mut().find(|(lt, lb, _, _)| {
                let ov = cb.min(*lb) - ct.max(*lt);
                ov > 0.5 * (cb - ct).min(*lb - *lt).max(1.0)
            }) {
                Some((lt, lb, ll, lr)) => {
                    *lt = lt.min(ct);
                    *lb = lb.max(cb);
                    *ll = ll.min(c.l);
                    *lr = lr.max(c.r);
                }
                None => lines.push((ct, cb, c.l, c.r)),
            }
        }
        if lines.len() < 3 {
            out.push(r);
            continue;
        }
        let panel_w = (r.r - r.l).max(1.0);
        let coverage = inside.iter().map(|c| area(c.l, c.t, c.r, c.b)).sum::<f32>()
            / area(r.l, r.t, r.r, r.b).max(1.0);
        let mut widths: Vec<f32> = lines.iter().map(|(_, _, l, rr)| rr - l).collect();
        widths.sort_by(f32::total_cmp);
        // A figure's text is ragged: a title line, small axis/tick labels, and
        // OCR boxes over the plot area come out at wildly different heights,
        // whereas a real text panel is set in one face with constant leading.
        // Require near-uniform line heights (median absolute deviation ≤ 35%
        // of the median) so an uncaptioned chart keeps its crop even when its
        // labels are dense enough to pass the coverage gate (#173) — garbled
        // OCR of its bars is not content.
        let mut heights: Vec<f32> = lines.iter().map(|(t, b, _, _)| b - t).collect();
        heights.sort_by(f32::total_cmp);
        let h_med = heights[heights.len() / 2].max(1.0);
        let mut devs: Vec<f32> = heights.iter().map(|h| (h - h_med).abs()).collect();
        devs.sort_by(f32::total_cmp);
        let uniform = devs[devs.len() / 2] <= 0.35 * h_med;
        let text_panel = coverage >= 0.2 && widths[widths.len() / 2] >= 0.45 * panel_w && uniform;
        if !text_panel {
            out.push(r);
            continue;
        }
        lines.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut heights: Vec<f32> = lines.iter().map(|(t, b, _, _)| b - t).collect();
        heights.sort_by(f32::total_cmp);
        let h = heights[heights.len() / 2].max(1.0);
        let mut gaps: Vec<f32> = lines
            .windows(2)
            .map(|w| (w[1].0 - w[0].1).max(0.0))
            .collect();
        gaps.sort_by(f32::total_cmp);
        let leading = if gaps.is_empty() {
            0.0
        } else {
            gaps[gaps.len() / 2]
        };
        let brk = (1.8 * leading).max(0.75 * h);
        let mut para: Option<(f32, f32, f32, f32)> = None; // (l, t, r, b) union
        for (t, b, l, rr) in &lines {
            match &mut para {
                Some((pl, _, pr, pb)) if *t - *pb <= brk => {
                    *pl = pl.min(*l);
                    *pr = pr.max(*rr);
                    *pb = pb.max(*b);
                }
                _ => {
                    if let Some((pl, pt, pr, pb)) = para.take() {
                        demoted_paras.push(Region {
                            label: "text",
                            score: r.score,
                            l: pl,
                            t: pt,
                            r: pr,
                            b: pb,
                        });
                    }
                    para = Some((*l, *t, *rr, *b));
                }
            }
        }
        if let Some((pl, pt, pr, pb)) = para {
            demoted_paras.push(Region {
                label: "text",
                score: r.score,
                l: pl,
                t: pt,
                r: pr,
                b: pb,
            });
        }
        demoted_boxes.push((r.l, r.t, r.r, r.b));
    }
    // The paragraphs are rebuilt from *all* of the panel's cells, so any
    // surviving text region inside a demoted panel (an orphan cluster or a
    // layout-detected fragment — pictures no longer swallow them, #165) would
    // say the same words twice. Consume those; wrappers and pictures stay.
    if !demoted_boxes.is_empty() {
        out.retain(|r| {
            r.label == "picture" || is_wrapper(r.label) || {
                let ra = area(r.l, r.t, r.r, r.b).max(1.0);
                !demoted_boxes
                    .iter()
                    .any(|&(l, t, rr, b)| inter(r, l, t, rr, b) / ra > 0.5)
            }
        });
    }
    // docling's "Remove regular clusters that are included in wrappers" (a
    // regular > 80 % inside a table is absorbed by it) already ran as
    // [`drop_contained_regulars`], but before this demotion created new
    // regulars. Apply it to them too: a panel that coincides with a table (a
    // dense data table detected as picture 0.80 and table 0.62 on one box;
    // `_handle_cross_type_overlaps` keeps both once the picture is ≥ 0.1 more
    // confident) rebuilds the table's words as a paragraph the grid already
    // renders. A panel inside another picture is left as it was.
    demoted_paras.retain(|p| {
        let pa = area(p.l, p.t, p.r, p.b).max(1.0);
        !out.iter()
            .any(|s| is_table_like(s.label) && inter(p, s.l, s.t, s.r, s.b) / pa > 0.8)
    });
    out.extend(demoted_paras);
    *regions = out;
}

/// Drop a `picture` detection covering more than 90 % of the page — docling's
/// `LayoutPostprocessor._process_special_clusters` "Filter out full-page
/// pictures" (upstream since 2.15), applied to the thresholded detections
/// before overlap resolution. A box that big is the page itself, not a figure
/// on it: the layout model emits one for a whole-page diagram (a LaTeX figure
/// PDF cropped to its drawing), a plate, or a scan, and keeping it would swallow
/// every text cell on the page as picture children — the diagram's labels and
/// caption vanish behind a lone `<!-- image -->`, where docling reads them out as
/// text. `page_w`/`page_h` is the display-frame page box.
pub fn drop_full_page_pictures(regions: &mut Vec<Region>, page_w: f32, page_h: f32) {
    let page_area = (page_w * page_h).max(1.0);
    regions.retain(|r| r.label != "picture" || area(r.l, r.t, r.r, r.b) / page_area <= 0.90);
}

/// Drop a `picture` detection that is a small, empty, low-confidence margin box on
/// a **text page** — a false positive the RT-DETR layout sometimes emits (e.g.
/// `right_to_left_02`'s phantom right-column picture, score 0.40); docling does not
/// emit it. The gate is deliberately narrow so a genuine figure is never dropped:
/// (1) only on pages with a digital text layer — image/scanned/figure pages have
/// no `cells` yet at this point (OCR runs later), so their pictures, which *are*
/// the content, are kept; (2) only a box covering < 25 % of the page (a margin
/// artifact, not a dominant figure); (3) only when it contains no text and scores
/// below 0.5 (real empty figures in the corpus all score ≥ 0.86).
pub fn drop_false_pictures(
    regions: &mut Vec<Region>,
    cells: &[TextCell],
    page_w: f32,
    page_h: f32,
) {
    if cells.iter().all(|c| c.text.trim().is_empty()) {
        return; // no digital text layer (image/scanned page) — keep all pictures
    }
    // A text-document page carries several text-bearing non-picture regions (so a
    // spurious margin picture is clearly extra). A slide / figure page has at most
    // one — there the picture is the content, so never drop it.
    let content_regions = regions
        .iter()
        .filter(|r| r.label != "picture" && !region_text(r, cells).trim().is_empty())
        .count();
    if content_regions < 2 {
        return;
    }
    let page_area = (page_w * page_h).max(1.0);
    regions.retain(|r| {
        if r.label != "picture" || r.score >= 0.5 {
            return true;
        }
        if area(r.l, r.t, r.r, r.b) / page_area >= 0.25 {
            return true; // a dominant figure, not a margin artifact
        }
        // Keep it if any text cell falls mostly inside (a real captioned/labelled
        // figure); drop only the genuinely empty low-confidence boxes.
        cells.iter().any(|c| {
            let ca = area(c.l, c.t, c.r, c.b).max(1.0);
            !c.text.trim().is_empty() && inter(r, c.l, c.t, c.r, c.b) / ca > 0.5
        })
    });
}

/// A small digit-only region in the top/bottom margin: a page number. docling
/// emits `right_to_left_02`'s bottom `11` as the page's *first* text item (its
/// reading-order model floats the page number to the front), whereas our
/// position-based ordering would place a bottom region last.
fn is_page_number(region: &Region, cells: &[TextCell], page_h: f32) -> bool {
    let t = region_text(region, cells);
    let t = t.trim();
    !t.is_empty()
        && t.chars().all(|c| c.is_ascii_digit())
        && (region.b - region.t).abs() < 30.0
        && (region.t < page_h * 0.12 || region.b > page_h * 0.88)
}

/// docling's `form` / `key_value_region` *containers* (2.123, docling#4064):
/// every region sitting > 0.8 inside one — text, list items, and since #4064
/// tables and pictures too — is that container's child. Children are
/// reading-ordered among themselves and emitted as one block where the
/// container falls in the page's top-level order (a `form_area` /
/// `key_value_area` group upstream), instead of interleaving with the text
/// around the form. A child inside several containers belongs to the smallest
/// (then most confident, then first); a container with children shrinks to
/// their union for the top-level ordering, like upstream's bbox adjustment.
///
/// [`assemble_page`] writes each container as that group (#1233), its
/// children inside; the Markdown is exactly upstream's — a group prints only
/// its children. Page headers and footers are no container's children: docling
/// assembles them apart from the body.
///
/// `cids` are the items' positions in docling's assembly order
/// ([`cluster_cids`]) — the reading-order predictor's same-row rule (#424)
/// pairs consecutive ones, within the top level and within each container.
fn order_with_containers<T: Clone>(
    items: &mut Vec<T>,
    cids: &[usize],
    page_w: f32,
    page_h: f32,
    separators: &[crate::reading_order::Separator],
    reg: impl Fn(&T) -> &Region,
) {
    let is_container = |r: &Region| matches!(r.label, "form" | "key_value_region");
    let containers: Vec<usize> = (0..items.len())
        .filter(|&i| is_container(reg(&items[i])))
        .collect();
    if containers.is_empty() {
        order_regions(items, cids, page_w, page_h, separators, reg);
        return;
    }
    // Parent container per item (containers never nest in each other here —
    // upstream assigns regulars and tables/pictures only).
    let mut parent: Vec<Option<usize>> = vec![None; items.len()];
    for i in 0..items.len() {
        let r = reg(&items[i]);
        // Page furniture is no container's child (docling assembles headers
        // and footers apart from the body).
        if is_container(r) || matches!(r.label, "page_header" | "page_footer") {
            continue;
        }
        let ra = area(r.l, r.t, r.r, r.b).max(1.0);
        let mut best: Option<(usize, f32, f32)> = None; // (idx, area, -score)
        for &c in &containers {
            let cr = reg(&items[c]);
            if inter(r, cr.l, cr.t, cr.r, cr.b) / ra > 0.8 {
                let key = (area(cr.l, cr.t, cr.r, cr.b), -cr.score);
                if best.is_none_or(|(_, a, s)| key.0 < a || (key.0 == a && key.1 < s)) {
                    best = Some((c, key.0, key.1));
                }
            }
        }
        parent[i] = best.map(|(c, _, _)| c);
    }
    // Top-level pass: non-children plus the containers, the latter shrunk to
    // their children's union.
    let mut top: Vec<(usize, Region)> = Vec::new();
    for i in 0..items.len() {
        if parent[i].is_some() {
            continue;
        }
        let mut r = reg(&items[i]).clone();
        if is_container(&r) {
            let kids: Vec<&Region> = (0..items.len())
                .filter(|&k| parent[k] == Some(i))
                .map(|k| reg(&items[k]))
                .collect();
            if !kids.is_empty() {
                r.l = kids.iter().map(|k| k.l).fold(f32::INFINITY, f32::min);
                r.t = kids.iter().map(|k| k.t).fold(f32::INFINITY, f32::min);
                r.r = kids.iter().map(|k| k.r).fold(f32::NEG_INFINITY, f32::max);
                r.b = kids.iter().map(|k| k.b).fold(f32::NEG_INFINITY, f32::max);
            }
        }
        top.push((i, r));
    }
    let top_cids: Vec<usize> = top.iter().map(|(i, _)| cids[*i]).collect();
    order_regions(&mut top, &top_cids, page_w, page_h, separators, |it| &it.1);
    let mut out: Vec<T> = Vec::with_capacity(items.len());
    for (i, _) in top {
        if is_container(reg(&items[i])) {
            let kid_idx: Vec<usize> = (0..items.len()).filter(|&k| parent[k] == Some(i)).collect();
            let mut kids: Vec<T> = kid_idx.iter().map(|&k| items[k].clone()).collect();
            let kid_cids: Vec<usize> = kid_idx.iter().map(|&k| cids[k]).collect();
            // A container's children are ordered without the page's
            // separators, as upstream (`page_separators if parent_ref is None`).
            order_regions(&mut kids, &kid_cids, page_w, page_h, &[], &reg);
            out.push(items[i].clone());
            out.extend(kids);
        } else {
            out.push(items[i].clone());
        }
    }
    *items = out;
}

/// docling's container labels (`CONTAINER_LABELS`): a `form` and a
/// `key_value_region` hold the regions inside them.
fn is_container_label(label: &str) -> bool {
    matches!(label, "form" | "key_value_region")
}

/// Wrap the nodes from `start` on — a container's children — in docling's
/// group for it (`ReadingOrderModel`: `out_doc.add_group(label=FORM_AREA |
/// KEY_VALUE_AREA, parent=…)`, named by its default `"group"`, no `prov`).
/// An empty container is an empty group, as upstream writes it. Every
/// serializer but the JSON renders a group as its children, so the Markdown
/// is the flattened children it always was.
fn close_container_group(nodes: &mut Vec<Node>, container: &Region, start: usize) {
    let children = nodes.split_off(start.min(nodes.len()));
    let label = if container.label == "form" {
        "form_area"
    } else {
        "key_value_area"
    };
    nodes.push(Node::Group {
        label: label.into(),
        name: Some("group".into()),
        layer: None,
        children,
    });
}

/// Furniture / not-yet-emitted labels.
fn is_skipped(label: &str) -> bool {
    matches!(
        label,
        "page_header" | "page_footer" | "form" | "key_value_region"
    )
}

/// Reading-order sort of a page's regions, via the ported rule-based
/// [`reading_order`](crate::reading_order) predictor (docling's
/// `ReadingOrderPredictor`): an up/down geometry graph with same-row links
/// between `cids`-consecutive elements (#424), down links between
/// `cids`-consecutive text that overlaps slightly (docling#4276), horizontal
/// dilation and a depth-first traversal, with `page_header`/`page_footer` ordered as their own
/// groups (first/last) as docling does.
fn order_regions<T: Clone>(
    items: &mut Vec<T>,
    cids: &[usize],
    page_w: f32,
    page_h: f32,
    separators: &[crate::reading_order::Separator],
    reg: impl Fn(&T) -> &Region,
) {
    let boxes: Vec<(f32, f32, f32, f32)> = items
        .iter()
        .map(|it| {
            let r = reg(it);
            (r.l, r.t, r.r, r.b)
        })
        .collect();
    let is_header: Vec<bool> = items
        .iter()
        .map(|it| reg(it).label == "page_header")
        .collect();
    let is_footer: Vec<bool> = items
        .iter()
        .map(|it| reg(it).label == "page_footer")
        .collect();
    let is_graphic: Vec<bool> = items
        .iter()
        .map(|it| matches!(reg(it).label, "table" | "picture" | "code"))
        .collect();
    let order = crate::reading_order::order_page_with_separators(
        &boxes,
        cids,
        &is_header,
        &is_footer,
        &is_graphic,
        page_w,
        page_h,
        separators,
    );
    *items = order.iter().map(|&i| items[i].clone()).collect();
}

/// The regions and `cids` of an OCR page as its reading order should see them:
/// the one-line regions of cells the layout model gave no region
/// ([`add_orphan_regions`]) levelled row by row
/// ([`level_rows`](crate::reading_order::level_rows)). Regions the model
/// found keep their boxes — it draws them over whole blocks.
fn level_orphan_rows(
    mut regions: Vec<Region>,
    cids: Vec<usize>,
    page_w: f32,
) -> (Vec<Region>, Vec<usize>) {
    let mut boxes: Vec<(f32, f32, f32, f32)> =
        regions.iter().map(|r| (r.l, r.t, r.r, r.b)).collect();
    let orphan: Vec<bool> = regions
        .iter()
        .map(|r| r.label == "text" && r.score == 0.0)
        .collect();
    let cids = crate::reading_order::level_rows(&mut boxes, cids, &orphan, page_w);
    for (r, (_, t, _, b)) in regions.iter_mut().zip(boxes) {
        (r.t, r.b) = (t, b);
    }
    (regions, cids)
}

/// The page's reading-order separators (docling#4276, #1092): its rules
/// ([`PdfPage::shapes`]) against its top-level regions — docling's page
/// elements, each structural when it holds text or is a graphic (a form or
/// key-value container holds no text of its own upstream). Empty when
/// `DOCLING_RS_PDF_ORDER_SEPARATORS` is off (docling's
/// `use_reading_order_separators`, on by default).
fn page_separators(page: &PdfPage, regions: &[Region]) -> Vec<crate::reading_order::Separator> {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let enabled = *ENABLED.get_or_init(|| {
        docling_core::env::nonempty("DOCLING_RS_PDF_ORDER_SEPARATORS").is_none()
            || docling_core::env::flag("DOCLING_RS_PDF_ORDER_SEPARATORS")
    });
    let shapes = &page.shapes;
    if !enabled || (shapes.lines.is_empty() && shapes.boxes.is_empty()) {
        return Vec::new();
    }
    let h = page.height;
    let bl = |[l, t, r, b]: [f32; 4]| [l, h - b, r, h - t];
    let texts = region_texts_exclusive(regions, &page.cells);
    let elements: Vec<crate::reading_order::SeparatorContext> = regions
        .iter()
        .zip(&texts)
        .map(|(r, text)| {
            let graphic = matches!(r.label, "table" | "picture" | "code");
            let container = matches!(r.label, "form" | "key_value_region");
            crate::reading_order::SeparatorContext {
                l: r.l,
                b: h - r.b,
                r: r.r,
                t: h - r.t,
                has_text: !graphic && !container && !text.trim().is_empty(),
                graphic,
            }
        })
        .collect();
    let lines: Vec<[f32; 4]> = shapes.lines.iter().map(|&b| bl(b)).collect();
    let boxes: Vec<[f32; 4]> = shapes.boxes.iter().map(|&b| bl(b)).collect();
    crate::reading_order::build_separators(page.width, h, &elements, &lines, &boxes)
}

/// docling's assembly order of a page's clusters (`LayoutPostprocessor`'s
/// final `_sort_clusters(mode="id")`, #424): each region's rank when sorted by
/// its first source cell, then by top edge, then left edge; a region with no
/// cells sorts after every one that has some. docling numbers its page
/// elements (`cid`) in this order, and the reading-order predictor's same-row
/// rule pairs elements with consecutive numbers, so the ranks are what
/// [`order_with_containers`] hands the predictor.
///
/// A regular region's first cell is the smallest index among the cells it
/// claims. A table, picture or container has no cells of its own upstream
/// either — its cells are its *children's*: the regular clusters > 0.8 inside
/// it, and upstream every cell no regular cluster claimed is an orphan cluster
/// of its own, so a table's interior text (which no regular cluster claims)
/// reaches the table through those orphans. Here that is the cells > 0.8
/// inside the region plus the claimed cells of the regular regions > 0.8
/// inside it. Without the interior cells every table would sort last, and two
/// side-by-side tables would then be consecutive and row-linked — reading the
/// right table's caption ahead of the left column's headings (2206 page 8).
pub fn cluster_cids(regions: &[Region], cells: &[TextCell]) -> Vec<usize> {
    let owned = assign_cells(regions, cells);
    let first_cell: Vec<usize> = regions
        .iter()
        .enumerate()
        .map(|(i, r)| {
            if claims_cells(r) {
                return owned[i].iter().copied().min().unwrap_or(usize::MAX);
            }
            let interior = cells
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    !c.text.trim().is_empty()
                        && inter(r, c.l, c.t, c.r, c.b) / area(c.l, c.t, c.r, c.b).max(1.0) > 0.8
                })
                .map(|(ci, _)| ci)
                .min();
            let children = regions
                .iter()
                .enumerate()
                .filter(|(j, child)| {
                    *j != i && claims_cells(child) && {
                        let ca = area(child.l, child.t, child.r, child.b).max(1.0);
                        inter(r, child.l, child.t, child.r, child.b) / ca > 0.8
                    }
                })
                .filter_map(|(j, _)| owned[j].iter().copied().min())
                .min();
            interior
                .into_iter()
                .chain(children)
                .min()
                .unwrap_or(usize::MAX)
        })
        .collect();
    let mut by_source: Vec<usize> = (0..regions.len()).collect();
    // Stable, like Python's `sorted`: full ties keep the layout order.
    by_source.sort_by(|&a, &b| {
        first_cell[a]
            .cmp(&first_cell[b])
            .then(regions[a].t.total_cmp(&regions[b].t))
            .then(regions[a].l.total_cmp(&regions[b].l))
    });
    let mut cids = vec![0; regions.len()];
    for (rank, &i) in by_source.iter().enumerate() {
        cids[i] = rank;
    }
    cids
}

/// Clean a region's assembled text: undo soft-hyphen line wraps, map curly
/// quotes and the ellipsis to ASCII (matching docling), and collapse runs of
/// whitespace. pdfium emits the line-wrap hyphen as U+0002 in this corpus
/// (U+00AD elsewhere), so `word\u{2} continuation` is one hyphenated word —
/// drop the hyphen + the joining space and merge (`com\u{2} pact` → `compact`,
/// `end-to\u{2} end` → `end-toend`), exactly as docling does.
///
/// Token spacing is otherwise left as the geometric join produced it. We do not
/// tighten punctuation spacing: docling preserves the PDF's own spaces (it keeps
/// `{ ahn }`, `Name 1 .`, `[ 9 ]`), and a geometric gap heuristic diverges from
/// it more than a plain single-space join does.
/// An ordered-list enumeration marker at the start of a list item: leading ASCII
/// digits followed by `.`, e.g. `1. Undo/Redo` → `(1, "Undo/Redo")`. Returns
/// `None` when the text doesn't start with `digits.`.
/// docling's `ListItemMarkerProcessor` bullet patterns
/// (`docling/models/postprocessing/list_marker_processor.py`), one glyph each.
/// The last eight are docling#5043's Symbol/Wingdings bullets as the fonts'
/// private-use code points ([`PUA_FONT_BULLETS`]).
const LIST_BULLET_MARKERS: &str = "\u{2022}\u{2023}\u{25E6}\u{2043}\u{204C}\u{204D}\u{2219}\u{25AA}\u{25AB}\u{25CF}\u{25CB}-*+•·‣⁃►▶▸➤➢✓✔✗✘\u{F0B7}\u{F0A7}\u{F06E}\u{F076}\u{F0D8}\u{F0E0}\u{F0FC}\u{F0A8}";

/// Symbol and Wingdings bullets as the fonts' private-use code points
/// (docling#5043) — what the text layer of a Word-exported PDF holds when its
/// ToUnicode CMap maps the symbol-font byte to `U+F000 + byte` (`U+F0B7` is
/// Symbol's `•`; `U+F0A7`/`U+F06E`/`U+F0A8` Wingdings' squares, `U+F076`
/// its `❖`, `U+F0D8`/`U+F0E0` its arrows, `U+F0FC` its tick). A bullet
/// class of their own, so the glued-bullet strip in [`list_item_node`]
/// drops them too.
const PUA_FONT_BULLETS: [char; 8] = [
    '\u{F0B7}', '\u{F0A7}', '\u{F06E}', '\u{F076}', '\u{F0D8}', '\u{F0E0}', '\u{F0FC}', '\u{F0A8}',
];

/// docling's numbered-marker patterns as byte-length scanners over the start
/// of the text, in its first-wins order (the compound ones first, as they are
/// the more specific). Each returns the marker's candidate lengths, longest
/// (greedy) first — the alternatives Python's regex would backtrack through
/// before the `\s(.+)` tail. Hand-rolled rather than `regex` because this file
/// is part of the `pdf-text` (wasm) build, where the `regex` crate is not.
/// `\d` is Unicode-aware in Python, hence `char::is_numeric`; the letters are
/// ASCII classes in both.
const LIST_NUMBERED_MARKERS: &[fn(&str) -> Vec<usize>] = &[
    // `\d+(?:\.\d+)+\.?` — 1.1  1.2.3  1.1.
    |s| {
        let mut i = digits(s, 0);
        if i == 0 {
            return Vec::new();
        }
        let mut groups = 0;
        while s[i..].starts_with('.') && digits(s, i + 1) > i + 1 {
            i = digits(s, i + 1);
            groups += 1;
        }
        if groups == 0 {
            return Vec::new();
        }
        if s[i..].starts_with('.') {
            vec![i + 1, i]
        } else {
            vec![i]
        }
    },
    // `\d+\.?[a-zA-Z]\.` — 9a. 3.a.
    |s| digits_dot_letter(s, 0, '.').into_iter().collect(),
    // `\d+\.?[a-zA-Z]\)` — 9a) 3.a)
    |s| digits_dot_letter(s, 0, ')').into_iter().collect(),
    // `\(\d+\.?[a-zA-Z]\)` — (9a) (3.a)
    |s| {
        if !s.starts_with('(') {
            return Vec::new();
        }
        digits_dot_letter(s, 1, ')').into_iter().collect()
    },
    // `\d+\.` — 1. 2. 3.
    |s| digits_then(s, 0, '.').into_iter().collect(),
    // `\d+\)` — 1) 2) 3)
    |s| digits_then(s, 0, ')').into_iter().collect(),
    // `\(\d+\)` — (1) (2) (3)
    |s| {
        if !s.starts_with('(') {
            return Vec::new();
        }
        digits_then(s, 1, ')').into_iter().collect()
    },
    // `\[\d+\]` — [1] [2] [3]
    |s| {
        if !s.starts_with('[') {
            return Vec::new();
        }
        digits_then(s, 1, ']').into_iter().collect()
    },
    // `[ivxlcdm]+\.` — i. ii. iii.
    |s| class_run_then(s, "ivxlcdm", '.').into_iter().collect(),
    // `[IVXLCDM]+\.` — I. II. III.
    |s| class_run_then(s, "IVXLCDM", '.').into_iter().collect(),
    // `[a-z]\.` / `[A-Z]\.` / `[a-z]\)` / `[A-Z]\)`
    |s| {
        letter_then(s, char::is_ascii_lowercase, '.')
            .into_iter()
            .collect()
    },
    |s| {
        letter_then(s, char::is_ascii_uppercase, '.')
            .into_iter()
            .collect()
    },
    |s| {
        letter_then(s, char::is_ascii_lowercase, ')')
            .into_iter()
            .collect()
    },
    |s| {
        letter_then(s, char::is_ascii_uppercase, ')')
            .into_iter()
            .collect()
    },
];

/// Byte offset just past the run of `\d` characters starting at `from`
/// (`from` itself when there is none).
fn digits(s: &str, from: usize) -> usize {
    s[from..]
        .char_indices()
        .find(|(_, c)| !c.is_numeric())
        .map_or(s.len(), |(i, _)| from + i)
}

/// `\d+<close>` from `from`: the length through `close`, if it matches.
fn digits_then(s: &str, from: usize, close: char) -> Option<usize> {
    let end = digits(s, from);
    (end > from && s[end..].starts_with(close)).then(|| end + close.len_utf8())
}

/// `\d+\.?[a-zA-Z]<close>` from `from`.
fn digits_dot_letter(s: &str, from: usize, close: char) -> Option<usize> {
    let mut i = digits(s, from);
    if i == from {
        return None;
    }
    if s[i..].starts_with('.') {
        i += 1;
    }
    let letter = s[i..].chars().next().filter(char::is_ascii_alphabetic)?;
    i += letter.len_utf8();
    s[i..].starts_with(close).then(|| i + close.len_utf8())
}

/// `[<class>]+<close>` at the start.
fn class_run_then(s: &str, class: &str, close: char) -> Option<usize> {
    let end = s
        .char_indices()
        .find(|(_, c)| !class.contains(*c))
        .map_or(s.len(), |(i, _)| i);
    (end > 0 && s[end..].starts_with(close)).then(|| end + close.len_utf8())
}

/// `[<letter class>]<close>` at the start.
fn letter_then(s: &str, class: fn(&char) -> bool, close: char) -> Option<usize> {
    let letter = s.chars().next().filter(class)?;
    let i = letter.len_utf8();
    s[i..].starts_with(close).then(|| i + close.len_utf8())
}

/// Whether `c` is a glyph lists are bulleted with.
pub(crate) fn is_bullet(c: char) -> bool {
    LIST_BULLET_MARKERS.contains(c)
}

/// docling's `ListItemMarkerProcessor.process_list_item`: the item's original
/// text is matched against `^(marker)\s(.+)` (DOTALL) for the bullet patterns,
/// then the numbered ones in order; a hit splits it into
/// `(marker, text, enumerated)`. `\s` is one Unicode whitespace character and
/// `.+` everything after it, which must be non-empty.
fn split_list_marker(text: &str) -> Option<(&str, &str, bool)> {
    let tail_after = |len: usize| -> Option<&str> {
        let ws = text[len..].chars().next()?;
        if !ws.is_whitespace() {
            return None;
        }
        let rest = &text[len + ws.len_utf8()..];
        (!rest.is_empty()).then_some(rest)
    };
    let first = text.chars().next()?;
    if LIST_BULLET_MARKERS.contains(first) {
        if let Some(rest) = tail_after(first.len_utf8()) {
            return Some((&text[..first.len_utf8()], rest, false));
        }
    }
    for matcher in LIST_NUMBERED_MARKERS {
        for len in matcher(text) {
            if let Some(rest) = tail_after(len) {
                return Some((&text[..len], rest, true));
            }
        }
    }
    None
}

/// A PDF `list_item` region as docling emits it: `ListItemMarkerProcessor`
/// splits the marker off (see [`split_list_marker`]), and docling-core's
/// Markdown list serializer (default `orig_list_item_marker_mode = AUTO`,
/// `ensure_valid_list_item_marker`) prints it as `N. text` for an `N.` marker
/// (`case_already_valid`: the marker verbatim); as `- text` for a bullet glyph
/// (no letter or digit in the marker: only the `-` the serializer adds); and
/// as `- a) text` / `- 1.2 text` / `- [3] text` for any other marker
/// (`case_auto`: the serializer's `-`, then the original marker) — spelled
/// here as a bullet item whose text carries the marker, the way the DOCX and
/// DOC backends already spell theirs: the Markdown fields then carry no
/// marker (the serializer applies `case_auto` to a marker it is given, so it
/// would print it a second time, `- (1) (1) text`), and the DocLang
/// `<marker>` rides in the [`ListItemDclx`] overlay. An item without a recognizable marker is
/// a plain bullet. The symbol-font bullets docling-parse filters out of its
/// cells (`•◦▪·*` glued to the text) are stripped before the match, as before.
fn list_item_node(text: &str, loc: [u16; 4], first_in_list: bool) -> Node {
    // docling's match runs on the text as docling-parse hands it over; the
    // glued symbol-font bullets it never sees are stripped only when the raw
    // text matches no marker (`•Text` → `Text`, but `• Text` → marker `•`).
    // The private-use Symbol/Wingdings bullets (docling#5043) are stripped
    // the same way: glued to the text they match no marker either, and a
    // PUA code left in the item text prints as tofu.
    let stripped = text
        .trim_start_matches(|c| {
            matches!(c, '•' | '◦' | '▪' | '·' | '*') || PUA_FONT_BULLETS.contains(&c)
        })
        .trim_start();
    let split = split_list_marker(text).or_else(|| split_list_marker(stripped));
    // The JSON's view of the item, whatever its Markdown spelling below:
    // docling's `orig` (the text the match ran on), `marker`, `text` and
    // `enumerated`. An item that matches no marker has an empty one there.
    let json = |orig: &str, marker: &str, body: &str, enumerated: bool| {
        Some(Box::new(ListItemSplit {
            orig: orig.to_string(),
            marker: marker.to_string(),
            text: body.to_string(),
            enumerated,
        }))
    };
    // The text the marker was found in: `text`, else `stripped`.
    let matched = if split_list_marker(text).is_some() {
        text
    } else {
        stripped
    };
    let bullet = |text: String, marker: &str, split| Node::ListItem {
        ordered: false,
        number: 0,
        first_in_list,
        text: md_escape(&text),
        level: 0,
        // docling keeps the marker as the DocLang list marker
        // (`<ldiv><marker>·</marker></ldiv>`); Markdown prints its own `-`.
        marker: Some(marker.to_string()),
        location: Some(loc),
        split,
        dclx: None,
        href: None,
        layer: None,
        anchors: Vec::new(),
    };
    // docling-core's `case_already_valid` is a *full* `\d+\.` match: `3.a.`
    // and `1.2` are `case_auto` markers (`- 3.a. text`), not item numbers.
    let is_number_dot = |m: &str| {
        m.strip_suffix('.')
            .is_some_and(|d| !d.is_empty() && d.chars().all(char::is_numeric))
    };
    match split {
        Some((marker, body, true)) if is_number_dot(marker) => {
            let number = parse_ordered_marker(marker).map_or(0, |(n, _)| n);
            Node::ListItem {
                ordered: true,
                number,
                first_in_list,
                text: md_escape(body),
                level: 0,
                marker: Some(marker.to_string()),
                location: Some(loc),
                split: json(matched, marker, body, true),
                dclx: None,
                href: None,
                layer: None,
                anchors: Vec::new(),
            }
        }
        // `case_auto`: a marker holding a letter or digit rides in the text,
        // so not in the Markdown `marker` (docling-core's serializer would add
        // it again); DocLang keeps it through the overlay, whose text is the
        // node's own, so the DocLang output is what it was.
        Some((marker, body, true)) => {
            let text = md_escape(&format!("{marker} {body}"));
            Node::ListItem {
                ordered: false,
                number: 0,
                first_in_list,
                text: text.clone(),
                level: 0,
                marker: None,
                location: Some(loc),
                split: json(matched, marker, body, true),
                dclx: Some(ListItemDclx {
                    ordered: false,
                    marker: Some(marker.to_string()),
                    text,
                    runs: Vec::new(),
                }),
                href: None,
                layer: None,
                anchors: Vec::new(),
            }
        }
        Some((marker, body, false)) => {
            bullet(body.to_string(), marker, json(matched, marker, body, false))
        }
        None => bullet(
            stripped.to_string(),
            "·",
            json(stripped, "", stripped, false),
        ),
    }
}

/// The strict-mode anchor pairs an item's whole-item link supersedes: the
/// pairs of `uri` whose anchor is part of the item's text.
fn drop_covered_anchors(links: &mut Vec<(String, String)>, uri: &str, item_text: &str) {
    links.retain(|(anchor, href)| !(href == uri && item_text.contains(anchor.as_str())));
}

/// A list item with docling's item `hyperlink` (#1388): the JSON writes it as
/// the item's `hyperlink` beside the raw `text`, the Markdown wraps the item's
/// text as `[text](uri)` (docling-core's serializer links the text after the
/// marker), and DocLang emits the `<href>` with the link markup stripped —
/// the [`Node::ListItem::href`] contract the HTML backend set up.
fn with_list_hyperlink(node: Node, hyperlink: Option<String>) -> Node {
    let Some(uri) = hyperlink else {
        return node;
    };
    match node {
        Node::ListItem {
            ordered,
            number,
            first_in_list,
            text,
            level,
            marker,
            location,
            split,
            dclx,
            layer,
            ..
        } => {
            let linked = docling_core::hyperlink::markdown_link(&text, &uri);
            let dclx = dclx.map(|mut d| {
                d.text = docling_core::hyperlink::markdown_link(&d.text, &uri);
                d
            });
            Node::ListItem {
                ordered,
                number,
                first_in_list,
                text: linked,
                level,
                marker,
                location,
                split,
                dclx,
                href: Some(uri),
                layer,
                anchors: Vec::new(),
            }
        }
        other => other,
    }
}

fn parse_ordered_marker(s: &str) -> Option<(u64, String)> {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let rest = s[digits.len()..].strip_prefix('.')?;
    let number = digits.parse().ok()?;
    Some((number, rest.trim_start().to_string()))
}

/// Escape markdown special characters the way docling-core's markdown serializer
/// does (`markdown.py` post_process): `_` → `\_`, then HTML-escape `&`, `<`, `>`
/// (quote=False, so quotes are left). Applied to prose (headings, list items,
/// paragraphs); code blocks, the formula placeholder, and table cells are left raw.
pub(crate) fn md_escape(text: &str) -> String {
    text.replace('_', "\\_")
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// [`clean_text_keep_wrap`] without the trailing soft hyphen: for text that is
/// not a paragraph fragment (headings, captions, cells, code).
fn clean_text(text: &str) -> String {
    let mut out = clean_text_keep_wrap(text);
    if out.ends_with('\u{ad}') {
        out.pop();
    }
    out
}

/// [`clean_text`], except that a soft hyphen ending the text survives: it is a
/// word split across a line break, and the paragraph merge
/// ([`merge_continuations`]) needs it to fuse `Veröffent\u{ad}` + `lichung`
/// into one word (#919). Stripped here, the fragment ended mid-word with
/// nothing to say so, and the two halves were joined with a space.
fn clean_text_keep_wrap(text: &str) -> String {
    let wrap = text.trim_end().ends_with('\u{ad}');
    let unwrapped = text
        .replace("\u{2} ", "")
        .replace("\u{ad} ", "")
        // any stray wrap hyphens not at a join
        .replace(['\u{2}', '\u{ad}'], "");
    // `pdf_keep_typography` (#921): legal citations and quoted terms tell
    // `„…“` and `‚…‘` from ASCII quotes, and `–` ranges from hyphens; the
    // folding erases that, so the opt-out keeps the glyphs as drawn.
    let replaced = if KEEP_TYPOGRAPHY.with(std::cell::Cell::get) {
        unwrapped
    } else {
        fold_typography(&unwrapped)
    };
    // The docling-parse sanitizer already placed the correct spacing (e.g.
    // justified double spaces); preserve internal runs of spaces, only
    // normalizing line breaks/tabs and trimming the ends.
    let out = replaced.replace(['\n', '\r', '\t'], " ").trim().to_string();
    let out = fold_presentation_forms(&out);
    let mut out = fix_arabic_lam_alef(&out);
    if wrap && !out.is_empty() {
        out.push('\u{ad}');
    }
    out
}

thread_local! {
    /// Whether the page being assembled keeps its typographic punctuation
    /// ([`PdfPage::keep_typography`]); set for the length of one
    /// [`assemble_page`] by [`TypographyScope`], so the text cleaners deep in
    /// it need no extra parameter.
    static KEEP_TYPOGRAPHY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the page being assembled is a text-layer page — one orphan
    /// region per line, no layout model — set by
    /// [`assemble_text_layer_page`]: its paragraph merge keeps the chain-head
    /// comparison (see [`crate::reading_order::predict_merges`]).
    static TEXT_LAYER_PAGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the page being assembled was read by [`crate::structure`]:
    /// a hyphen at a line's end before a capital is then a compound's own
    /// (`ML-` / `Modelle`), not a hyphenation's, and stays. The layout path
    /// drops it as docling does (`MLModelle`).
    static STRUCTURED_PAGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`assemble_page`] for a text-layer page (no layout model: the regions
/// are [`add_orphan_regions`]' lines).
pub fn assemble_text_layer_page(
    page: &PdfPage,
    regions: Vec<Region>,
    table_rows: &[Option<TableGrid>],
    enrichments: &[Option<Enrichment>],
    picture_scale: Option<f32>,
) -> (Vec<Node>, Vec<(String, String)>) {
    // A structured page's regions are blocks, as the layout model's are, and
    // merge as those do.
    let structured = page.line_styles.is_some();
    let was = STRUCTURED_PAGE.with(|k| k.replace(structured));
    let prev = TEXT_LAYER_PAGE.with(|k| k.replace(!structured));
    let out = assemble_page(page, regions, table_rows, enrichments, picture_scale);
    TEXT_LAYER_PAGE.with(|k| k.set(prev));
    STRUCTURED_PAGE.with(|k| k.set(was));
    out
}

/// Sets [`KEEP_TYPOGRAPHY`] for one page's assembly and restores it after.
struct TypographyScope(bool);

impl TypographyScope {
    fn set(keep: bool) -> Self {
        Self(KEEP_TYPOGRAPHY.with(|k| k.replace(keep)))
    }
}

impl Drop for TypographyScope {
    fn drop(&mut self) {
        KEEP_TYPOGRAPHY.with(|k| k.set(self.0));
    }
}

/// `DOCLING_RS_PDF_KEEP_TYPOGRAPHY` (#921): whether this process keeps
/// typographic punctuation as drawn unless a conversion says otherwise.
pub fn keep_typography_from_env() -> bool {
    docling_core::env::flag("DOCLING_RS_PDF_KEEP_TYPOGRAPHY")
}

/// docling-parse's sanitizer table (`pdf_sanitators/constants.h`) applied to
/// assembled text: single curly quotes become the ASCII apostrophe `'`,
/// double ones the ASCII `"` (docling-parse#349, 7.x — before it folded both
/// to `'`, which docling's groundtruth carried until its docling-parse 7
/// refresh), `‚` a comma, the dash family a hyphen.
fn fold_typography(text: &str) -> String {
    text.replace(['\u{2018}', '\u{2019}', '\u{201b}'], "'") // ‘ ’ ‛ → '
        .replace(['\u{201c}', '\u{201d}', '\u{201e}', '\u{201f}'], "\"") // “ ” „ ‟ → "
        .replace('\u{201a}', ",") // ‚ → ,
        .replace(
            [
                '\u{2010}', '\u{2011}', '\u{2012}', '\u{2013}', '\u{2014}', '\u{2015}', '\u{2212}',
            ],
            "-",
        ) // hyphen/dash family → -
        .replace('\u{2044}', "/") // ⁄ fraction slash → /
        .replace('\u{2022}', "\u{b7}") // • → · (docling never emits •; inline CCS-concept separators)
        .replace('\u{2026}', "...") // … → ...
}

/// The character folds of docling's `normalize_extracted_text` (docling#3929,
/// docling#5069) beyond [`fold_typography`]: Latin ligatures spelled out
/// (`ﬁ` → `fi`, `ﬅ`/`ﬆ` → `st`, Dutch `Ĳ`/`ĳ` → `IJ`/`ij`), the spurious
/// private-use glyph U+F0A0 some fonts emit dropped, and runs of Arabic
/// Presentation Forms-A/B (U+FB50–FDFF, U+FE70–FEFF) NFKC-folded back to the
/// canonical letters, so shaped Arabic (`ﻣﺎﺮﺱ` → `مارس`) is searchable. The
/// NFKC is per run, never global, so `x²`, `H₂O` and full-width forms
/// survive. The text layer already spells out U+FB00–FB06
/// (`textparse::decompose_ligatures`); folding them here too covers the
/// other text sources. Not typography: `pdf_keep_typography` keeps these.
pub(crate) fn fold_presentation_forms(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let is_arabic_form = |c: char| matches!(c, '\u{FB50}'..='\u{FDFF}' | '\u{FE70}'..='\u{FEFF}');
    let needs = |c: char| {
        matches!(
            c,
            '\u{FB00}'..='\u{FB06}' | '\u{132}' | '\u{133}' | '\u{F0A0}'
        ) || is_arabic_form(c)
    };
    if !text.chars().any(needs) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    for c in text.chars() {
        if is_arabic_form(c) {
            run.push(c);
            continue;
        }
        if !run.is_empty() {
            out.extend(run.nfkc());
            run.clear();
        }
        match c {
            '\u{FB00}' => out.push_str("ff"),
            '\u{FB01}' => out.push_str("fi"),
            '\u{FB02}' => out.push_str("fl"),
            '\u{FB03}' => out.push_str("ffi"),
            '\u{FB04}' => out.push_str("ffl"),
            '\u{FB05}' | '\u{FB06}' => out.push_str("st"),
            '\u{132}' => out.push_str("IJ"),
            '\u{133}' => out.push_str("ij"),
            '\u{F0A0}' => {}
            _ => out.push(c),
        }
    }
    if !run.is_empty() {
        out.extend(run.nfkc());
    }
    out
}

/// docling's `normalize_extracted_text` for a TableFormer cell (docling#5069):
/// cells get the same folds as body text — before, only `@ ` joined, so a
/// cell kept `it’s`, `“quoted”` and `• dot` where the paragraph beside it
/// read `it's`, `"quoted"`, `· dot`. The typography half honours
/// `pdf_keep_typography` like [`clean_text_keep_wrap`]; the Arabic lam-alef
/// reordering stays a body-text step (pdfium's visual-order runs).
fn normalize_table_text(text: &str) -> String {
    let text = if KEEP_TYPOGRAPHY.with(std::cell::Cell::get) {
        text.to_string()
    } else {
        fold_typography(text)
    };
    fold_presentation_forms(&text)
}

/// [`normalize_table_text`] over a TableFormer grid: the dense `rows` text and
/// the first-class `cells` the JSON / DocLang exports read.
fn normalize_grid(mut grid: TableGrid) -> TableGrid {
    for row in &mut grid.rows {
        for cell in row.iter_mut() {
            *cell = normalize_table_text(cell);
        }
    }
    for cell in &mut grid.cells {
        cell.text = normalize_table_text(&cell.text);
    }
    grid
}

/// pdfium decomposes the Arabic lam-alef ligature (لا / لإ / لأ / لآ) into its
/// glyph constituents in *visual* order — `alef-variant, lam` — but docling keeps
/// logical order, `lam, alef-variant`. Swap a mid-word `alef-variant + lam` back
/// to `lam + alef-variant`. "Mid-word" (the previous char is an Arabic letter)
/// distinguishes the ligature from the definite article `ال` (word-initial
/// `alef + lam`), which must stay. No-op for non-Arabic text.
fn fix_arabic_lam_alef(s: &str) -> String {
    let is_arabic_letter = |c: char| ('\u{0620}'..='\u{064A}').contains(&c);
    let chars: Vec<char> = s.chars().collect();
    if !chars.iter().any(|&c| is_arabic_letter(c)) {
        return s.to_string(); // no-op for non-Arabic text
    }
    // Pass 1: swap mid-word `alef-variant + lam` → `lam + alef-variant`. Only the
    // hamza/madda alef variants (إ أ آ) are safe: the definite article is always
    // plain `ا + ل`, so plain `alef + lam` is ambiguous (a legitimate `فعالة` vs a
    // reversed `لا` ligature look identical) — leaving plain alef alone avoids
    // corrupting legitimate words.
    let mut a: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, '\u{0622}' | '\u{0623}' | '\u{0625}')
            && chars.get(i + 1) == Some(&'\u{0644}')
            && i > 0
            && is_arabic_letter(chars[i - 1])
            // A preceding lam means this alef-variant is *already* the logical
            // `lam + alef` ligature; the following lam is the next syllable's
            // letter, not a reversed ligature — swapping it corrupts `لآل` → `للآ`
            // (e.g. التعلم الآلي → الآلي, not اللآي).
            && chars[i - 1] != '\u{0644}'
        {
            a.push('\u{0644}');
            a.push(c);
            i += 2;
            continue;
        }
        a.push(c);
        i += 1;
    }
    // Pass 2: insert a space at Arabic↔Latin boundaries (bidi script switch) that
    // pdfium runs together — docling separates the embedded Latin run (`وPython`
    // → `و Python`).
    let mut out: Vec<char> = Vec::with_capacity(a.len());
    for (j, &c) in a.iter().enumerate() {
        if j > 0 {
            let p = a[j - 1];
            if (is_arabic_letter(p) && c.is_ascii_alphabetic())
                || (p.is_ascii_alphabetic() && is_arabic_letter(c))
            {
                out.push(' ');
            }
        }
        out.push(c);
    }
    out.into_iter().collect()
}

/// docling's `PageAssembleModel._match_hyperlink`: the URI whose link
/// annotations cover at least half of the region's box, or `None`. Coverage is
/// intersection-over-region-area, **accumulated per URI** — a URL that wraps
/// across lines carries several annotation rects that sum toward the same
/// target. Ties resolve to the first-seen URI (Python's `max` over dict
/// insertion order); the winner still needs `>= 0.5`
/// (`_HYPERLINK_COVERAGE_THRESHOLD`).
pub(crate) fn region_hyperlink(
    region: &Region,
    links: &[crate::pdfium_backend::LinkAnnot],
) -> Option<String> {
    if links.is_empty() {
        return None;
    }
    let area = (region.r - region.l).max(0.0) * (region.b - region.t).max(0.0);
    if area <= 0.0 {
        return None;
    }
    let mut coverage: Vec<(&str, f32)> = Vec::new();
    for link in links {
        let ix = (region.r.min(link.r) - region.l.max(link.l)).max(0.0);
        let iy = (region.b.min(link.b) - region.t.max(link.t)).max(0.0);
        let c = ix * iy / area;
        match coverage.iter_mut().find(|(uri, _)| *uri == link.uri) {
            Some((_, acc)) => *acc += c,
            None => coverage.push((&link.uri, c)),
        }
    }
    let mut best: Option<(&str, f32)> = None;
    for (uri, c) in coverage {
        // Strictly greater keeps the first-seen URI on ties, like Python's max.
        if best.is_none_or(|(_, bc)| c > bc) {
            best = Some((uri, c));
        }
    }
    let (uri, c) = best?;
    (c >= 0.5).then(|| normalize_uri(uri))
}

/// The pydantic-`AnyUrl` normalization docling's hyperlink value passes
/// through on its way to the serializer: a URL with an authority but no path
/// gains a trailing `/` (`https://arxiv.org` → `https://arxiv.org/`). Other
/// AnyUrl canonicalizations (scheme/host lowercasing, percent-encoding) don't
/// occur in PDF link annotations in practice, so they are not reproduced.
fn normalize_uri(uri: &str) -> String {
    if let Some((_, rest)) = uri.split_once("://") {
        if !rest.is_empty() && !rest.contains(['/', '?', '#']) {
            return format!("{uri}/");
        }
    }
    uri.to_string()
}

/// Resolve each page hyperlink to the visible text it covers, as `(anchor, uri)`
/// in reading order. The anchor is the cells whose centre falls in the link rect,
/// joined left-to-right and cleaned the same way prose is (so it matches the
/// serialized text), deduped against the immediately-preceding link so pdfium's
/// occasional duplicate annotation doesn't double-list. Empty anchors are dropped.
pub(crate) fn resolve_link_anchors(page: &PdfPage) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    // Use per-word cells, not the line-merged `cells`: a link rect covers a few
    // words on a line, and a whole merged line cell would over-capture (its centre
    // lands in one link's rect, grabbing the entire line as that link's anchor).
    let words = if page.word_cells.is_empty() {
        &page.cells
    } else {
        &page.word_cells
    };
    for link in &page.links {
        // A cell participates when its centre row is inside the rect and it
        // overlaps the rect horizontally. A cell can be *wider* than the rect:
        // PDFs often draw a whole header line as one text run ("LinkedIn |
        // GitHub | Credly"), which docling-parse's word grouping keeps as one
        // cell even though each label carries its own link annotation —
        // centre-in-rect alone would hand the entire line to every link.
        // [`cell_text_in_rect`] clips such a cell to the tokens under the rect.
        let mut inside: Vec<(&TextCell, String)> = words
            .iter()
            .filter(|c| {
                let cy = (c.t + c.b) / 2.0;
                cy >= link.t && cy <= link.b && c.r.min(link.r) > c.l.max(link.l)
            })
            .filter_map(|c| {
                let text = cell_text_in_rect(c, link.l, link.r);
                (!text.is_empty()).then_some((c, text))
            })
            .collect();
        // Reading order: top band then left-to-right (link anchors are LTR).
        let band = inside
            .iter()
            .map(|(c, _)| (c.b - c.t).abs())
            .fold(0.0f32, f32::max)
            .max(1.0);
        inside.sort_by_key(|(c, _)| ((c.t / band).round() as i64, (c.l * 10.0) as i64));
        let anchor = clean_text(
            &inside
                .iter()
                .map(|(_, t)| t.trim())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
        );
        if anchor.is_empty() {
            continue;
        }
        if out
            .last()
            .is_some_and(|(a, u)| a == &anchor && u == &link.uri)
        {
            continue;
        }
        out.push((anchor, link.uri.clone()));
    }
    out
}

/// The part of a cell's text that lies under a link rect's x-range. A cell
/// fully inside the rect (by centre) returns its whole text. A wider cell is
/// split into whitespace tokens whose x-spans are estimated proportionally to
/// their character positions (kerning makes this approximate, so selection
/// snaps to whole tokens, never characters); tokens whose estimated centre
/// falls inside the rect are kept. Returns "" when nothing falls inside.
fn cell_text_in_rect(c: &TextCell, l: f32, r: f32) -> String {
    let cx = (c.l + c.r) / 2.0;
    if cx >= l && cx <= r && c.l >= l - (c.r - c.l) * 0.25 && c.r <= r + (c.r - c.l) * 0.25 {
        return c.text.trim().to_string();
    }
    let chars: Vec<char> = c.text.chars().collect();
    let n = chars.len();
    if n == 0 || c.r <= c.l {
        return String::new();
    }
    let per = (c.r - c.l) / n as f32;
    let mut out: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut start = 0usize;
    // A trailing sentinel space flushes the last token.
    for (i, &ch) in chars.iter().enumerate().chain(std::iter::once((n, &' '))) {
        if ch.is_whitespace() {
            if !token.is_empty() {
                let mid = c.l + (start as f32 + (i - start) as f32 / 2.0) * per;
                if mid >= l && mid <= r {
                    out.push(std::mem::take(&mut token));
                } else {
                    token.clear();
                }
            }
        } else {
            if token.is_empty() {
                start = i;
            }
            token.push(ch);
        }
    }
    out.join(" ")
}

/// Cells assigned to a region (best container), in reading order, joined.
fn region_text(region: &Region, cells: &[TextCell]) -> String {
    let inside: Vec<&TextCell> = cells
        .iter()
        .filter(|c| {
            let ca = area(c.l, c.t, c.r, c.b).max(1.0);
            inter(region, c.l, c.t, c.r, c.b) / ca > 0.5
        })
        .collect();
    cells_text(inside)
}

/// docling's exclusive cell assignment (`_assign_cells_to_clusters`): every
/// non-empty cell goes to the single best-overlapping *regular* region at
/// intersection-over-self > 0.2, and each region serializes exactly its
/// assigned cells. A cell under two overlapping boxes is emitted once (by the
/// better-covering one), and a cell only partially under its region — e.g.
/// normal_4pages' big section numeral, ~30 % inside the heading box — still
/// joins it (`## 들어가며 1`) instead of leaking as an orphan. Pictures and
/// wrappers never claim (docling walks regular clusters only); ties go to the
/// first region, like docling's strict `>` best-overlap scan.
pub fn region_texts_exclusive(regions: &[Region], cells: &[TextCell]) -> Vec<String> {
    let mut texts = region_texts_keep_wrap(regions, cells);
    for t in &mut texts {
        if t.ends_with('\u{ad}') {
            t.pop();
        }
    }
    texts
}

/// [`region_texts_exclusive`] with a region's trailing soft hyphen kept
/// (#919): the page assembler strips it and hands it to the paragraph it ends.
fn region_texts_keep_wrap(regions: &[Region], cells: &[TextCell]) -> Vec<String> {
    let owned = assign_cells(regions, cells);
    // Non-claimers (tables/wrappers/pictures) keep the inclusive > 0.5 text:
    // docling fills a special cluster's cells from its contained children, and
    // downstream table assembly gates on that text being non-empty.
    regions
        .iter()
        .zip(owned)
        .map(|(r, cs)| {
            if claims_cells(r) {
                cells_text_keep_wrap(cs.iter().map(|&i| &cells[i]).collect())
            } else {
                region_text(r, cells)
            }
        })
        .collect()
}

/// A *regular* region in docling's sense — one that claims cells. Pictures and
/// the wrappers (`table`, `document_index`, `form`, `key_value_region`) fill
/// their cells from contained children instead.
fn claims_cells(r: &Region) -> bool {
    r.label != "picture" && !is_wrapper(r.label)
}

/// docling's `_assign_cells_to_clusters`: each non-empty cell's index goes to
/// the single best-overlapping regular region at intersection-over-self > 0.2
/// (ties to the first region, like docling's strict `>` scan). One entry per
/// region, in region order.
pub(crate) fn assign_cells(regions: &[Region], cells: &[TextCell]) -> Vec<Vec<usize>> {
    let mut owned: Vec<Vec<usize>> = vec![Vec::new(); regions.len()];
    for (ci, c) in cells.iter().enumerate() {
        if c.text.trim().is_empty() {
            continue;
        }
        let ca = area(c.l, c.t, c.r, c.b).max(1.0);
        let mut best: Option<(usize, f32)> = None;
        for (i, r) in regions.iter().enumerate() {
            if !claims_cells(r) {
                continue;
            }
            let ov = inter(r, c.l, c.t, c.r, c.b) / ca;
            // A tie goes to an orphan region (score 0, its box the cells
            // it was made from) over a model region that only reaches the
            // cell once fitted: docling assigns a cell once, to the raw
            // boxes, and an orphan its fitted neighbour did not fold in
            // ([`fit_regions_to_cells`]) keeps it.
            let wins = |(bi, b): (usize, f32)| {
                ov > b || (ov == b && r.score == 0.0 && regions[bi].score != 0.0)
            };
            if ov > 0.2 && best.is_none_or(wins) {
                best = Some((i, ov));
            }
        }
        if let Some((i, _)) = best {
            owned[i].push(ci);
        }
    }
    owned
}

/// The ballot-box glyph a checkbox line can open with (#609): `Some(checked)`.
/// Empty boxes — `☐`, the white squares `□ ▢ ◻` and the shadowed `❏ ❐ ❑ ❒`
/// Word's checkbox bullets use — are unchecked; `☑ ☒ ⊠ ⌧ ▣ 🗹 🗷 🗵` are
/// checked. A bare tick or cross (`✓ ✗`) is a list bullet
/// ([`LIST_BULLET_MARKERS`]), not a box. Symbol-font boxes that reach the text
/// layer as Private Use Area codes or as their ASCII byte (Wingdings `o`,
/// `þ`) are not recognized: without the font the code is ambiguous (`U+F06F`
/// is Symbol's omicron too). The private-use codes docling#5043 made list
/// bullets ([`PUA_FONT_BULLETS`] — Wingdings' `U+F0A8` square and `U+F0FC`
/// tick among them) stay bullets here as well, as docling reads them.
pub(crate) fn checkbox_glyph(c: char) -> Option<bool> {
    match c {
        '☐' | '□' | '▢' | '◻' | '❏' | '❐' | '❑' | '❒' => Some(false),
        '☑' | '☒' | '⊠' | '⌧' | '▣' | '\u{1F5F9}' | '\u{1F5F7}' | '\u{1F5F5}' => {
            Some(true)
        }
        _ => None,
    }
}

/// `text` without its leading ballot-box glyph and the space after it — a
/// checkbox item's label is the option text, the box is its state.
pub(crate) fn strip_checkbox_glyph(text: &str) -> &str {
    let t = text.trim_start();
    match t.chars().next() {
        Some(c) if checkbox_glyph(c).is_some() => t[c.len_utf8()..].trim_start(),
        _ => text,
    }
}

/// Whether `sq` is a frame around text of its own rather than a checkbox: a
/// cell of letters or digits centred inside it — a drawing's numbered
/// callout, a key cap. A lone `x` or `v`, either case, is the tick typed into
/// a form's box and leaves it a checkbox; `✓ ✔ ✗ ✘` are no letters to begin
/// with (ZapfDingbats' `4` and `8` arrive as those since #1113).
fn frames_text(sq: &crate::checkbox::CheckBox, cells: &[TextCell]) -> bool {
    cells.iter().any(|c| {
        let (cx, cy) = ((c.l + c.r) / 2.0, (c.t + c.b) / 2.0);
        let text = c.text.trim();
        cx > sq.l
            && cx < sq.r
            && cy > sq.t
            && cy < sq.b
            && text.chars().any(char::is_alphanumeric)
            && !matches!(text, "x" | "X" | "v" | "V")
    })
}

/// Give every checklist line its own checkbox region (#609). The layout
/// model often reads a checklist as one `text` (or `list_item`) block — on
/// the reporter's ReportLab page all four options are one region, which then
/// printed as `First option Second option …`, and docling itself splits it
/// into two garbled paragraphs. What marks an item is on the page: a drawn
/// square just left of the line ([`crate::checkbox`]), or a ballot-box glyph
/// the line opens with ([`checkbox_glyph`]: `☐ Yes`, `☒ Done`). A region
/// whose lines carry either splits into a `checkbox_selected` /
/// `checkbox_unselected` region per marked line (its box spans the square
/// and the line; a following unmarked line — a wrapped label — stays with
/// it), so assembly emits [`Node::CheckboxItem`]s exactly as for the model's
/// own checkbox labels, the glyph stripped from the label. Lines above the
/// first mark stay one region of the original label. The first piece
/// replaces the region in place and the rest are appended, so per-region
/// slices indexed by the original order (table grids, enrichments — neither
/// applies to text) stay aligned.
///
/// A square counts for a line when its vertical centre lies on the line and
/// it sits just left of the line's first cell: no more than 1.5 sides (at
/// least 6 pt) of gap, at most 1 pt of overlap. Text set *inside* squares (a
/// comb field) never matches. A glyph counts when it opens the line and is
/// the line's only box glyph; a line with several (`☐ Yes ☐ No`) stays a text
/// piece of its own rather than become one item labelled `Yes ☐ No`. A
/// region the model already labelled a checkbox is not split, but its state
/// follows its first line's mark when it has one — the glyph or the square
/// is what the page says, the model's label a guess from the pixels (it read
/// a `☑ Bread` line as unselected). A square that frames a letter or a digit
/// (the numbered callout of a drawing, beside its legend) is no checkbox,
/// unless that text is a tick someone typed into the box ([`frames_text`]).
/// With neither on the page this is a no-op.
pub fn split_checkbox_lines(
    regions: &mut Vec<Region>,
    cells: &[TextCell],
    boxes: &[crate::checkbox::CheckBox],
) {
    let has_glyph = || {
        cells
            .iter()
            .any(|c| c.text.chars().any(|ch| checkbox_glyph(ch).is_some()))
    };
    if boxes.is_empty() && !has_glyph() {
        return;
    }
    let owned = assign_cells(regions, cells);
    let mut used = vec![false; boxes.len()];
    // Whether each square frames text of its own, asked only of a square
    // that faces a line: a page of comb fields or a calendar grid has
    // hundreds of squares and none in front of a line.
    let mut frame: Vec<Option<bool>> = vec![None; boxes.len()];
    let mut appended: Vec<Region> = Vec::new();
    for (i, mine) in owned.iter().enumerate() {
        let region = regions[i].clone();
        let model_checkbox = matches!(region.label, "checkbox_selected" | "checkbox_unselected");
        if !(model_checkbox || matches!(region.label, "text" | "list_item")) || mine.is_empty() {
            continue;
        }
        // The region's lines, top down: cells sharing a vertical centre band,
        // with the row's text in left-to-right order (for the glyph check).
        let mut sorted: Vec<&TextCell> = mine.iter().map(|&c| &cells[c]).collect();
        sorted.sort_by(|a, b| a.t.total_cmp(&b.t).then(a.l.total_cmp(&b.l)));
        // (l, t, r, b) of each line, and its cells.
        type Row<'c> = ((f32, f32, f32, f32), Vec<&'c TextCell>);
        let mut rows: Vec<Row> = Vec::new();
        for c in sorted {
            let mid = (c.t + c.b) / 2.0;
            match rows.last_mut() {
                Some((row, members)) if mid >= row.1 && mid <= row.3 => {
                    *row = (
                        row.0.min(c.l),
                        row.1.min(c.t),
                        row.2.max(c.r),
                        row.3.max(c.b),
                    );
                    members.push(c);
                }
                _ => rows.push(((c.l, c.t, c.r, c.b), vec![c])),
            }
        }
        // What each row does to the grouping.
        enum Mark {
            /// Opens a checkbox item (`square`: the drawn one, if any).
            Item {
                square: Option<usize>,
                checked: bool,
            },
            /// Several box glyphs on one line (`☐ Yes ☐ No`): a text piece of
            /// its own, closing the open item.
            Plain,
            /// Unmarked: continues the open piece (a wrapped label).
            Continue,
        }
        let mut marks: Vec<Mark> = Vec::with_capacity(rows.len());
        for ((l, t, _, b), members) in &rows {
            let square = boxes
                .iter()
                .enumerate()
                .filter(|&(k, sq)| {
                    let side = sq.r - sq.l;
                    let mid = (sq.t + sq.b) / 2.0;
                    let gap = l - sq.r;
                    !used[k]
                        && mid >= t - 2.0
                        && mid <= b + 2.0
                        && gap >= -1.0
                        && gap <= (1.5 * side).max(6.0)
                        && !*frame[k].get_or_insert_with(|| frames_text(sq, cells))
                })
                .min_by(|a, b| (l - a.1.r).total_cmp(&(l - b.1.r)))
                .map(|(k, _)| k);
            let mark = match square {
                Some(k) => {
                    used[k] = true;
                    Mark::Item {
                        square: Some(k),
                        checked: boxes[k].checked,
                    }
                }
                None => {
                    let mut members = members.clone();
                    members.sort_by(|a, b| a.l.total_cmp(&b.l));
                    let text: String = members.iter().map(|c| c.text.as_str()).collect();
                    let first = text.trim_start().chars().next().and_then(checkbox_glyph);
                    let glyphs = text
                        .chars()
                        .filter(|&c| checkbox_glyph(c).is_some())
                        .count();
                    match (first, glyphs) {
                        (Some(checked), 1) => Mark::Item {
                            square: None,
                            checked,
                        },
                        (_, 0) => Mark::Continue,
                        _ => Mark::Plain,
                    }
                }
            };
            marks.push(mark);
        }
        // A region the model already labelled a checkbox keeps its extent;
        // only its state follows the mark — a glyph or a drawn square is the
        // page's own record, where the model reads it off the pixels (on a
        // `☑ Bread` line Heron says unselected).
        if model_checkbox {
            if let Some(Mark::Item { checked, .. }) = marks.first() {
                regions[i].label = if *checked {
                    "checkbox_selected"
                } else {
                    "checkbox_unselected"
                };
            }
            continue;
        }
        if !marks.iter().any(|m| matches!(m, Mark::Item { .. })) {
            continue;
        }
        // Group rows: a marked row opens an item; an unmarked one continues
        // the open group (the leading group keeps the region's own label).
        let mut pieces: Vec<Region> = Vec::new();
        for ((row, _), mark) in rows.iter().zip(&marks) {
            match mark {
                Mark::Item { square, checked } => {
                    let (mut l, mut t, mut r, mut b) = *row;
                    if let Some(s) = square.map(|k| &boxes[k]) {
                        (l, t, r, b) = (l.min(s.l), t.min(s.t), r.max(s.r), b.max(s.b));
                    }
                    pieces.push(Region {
                        label: if *checked {
                            "checkbox_selected"
                        } else {
                            "checkbox_unselected"
                        },
                        score: region.score,
                        l,
                        t,
                        r,
                        b,
                    });
                }
                Mark::Plain => pieces.push(Region {
                    l: row.0,
                    t: row.1,
                    r: row.2,
                    b: row.3,
                    ..region.clone()
                }),
                Mark::Continue => match pieces.last_mut() {
                    Some(p) => {
                        p.l = p.l.min(row.0);
                        p.t = p.t.min(row.1);
                        p.r = p.r.max(row.2);
                        p.b = p.b.max(row.3);
                    }
                    None => pieces.push(Region {
                        l: row.0,
                        t: row.1,
                        r: row.2,
                        b: row.3,
                        ..region.clone()
                    }),
                },
            }
        }
        let mut pieces = pieces.into_iter();
        if let Some(first) = pieces.next() {
            regions[i] = first;
        }
        appended.extend(pieces);
    }
    regions.extend(appended);
}

/// Resolve a `text` region that contains other regular regions (#1101).
///
/// RT-DETR sometimes proposes one low-score `text` box over several
/// consecutive paragraphs *and* higher-score boxes over only some of their
/// lines — on `dotnet-csharp-language-reference` p. 791 the continuation
/// lines of two paragraphs, so the first line of each sits in the big box
/// alone. `greedy` keeps all of them (the container is the less confident
/// one, so it is never the one found "inside"), and cell ownership hands
/// every line to the highest-score box over it: the container ends up with
/// the lines no small box covers and emits them as one block — the first
/// lines of unrelated paragraphs glued together — while the rest reads on
/// its own (pp. 112 and 522 of the same book, on the current build: a
/// paragraph's opening lines after its tail). docling's regular
/// `_remove_overlapping_clusters` would group the boxes (containment > 0.8)
/// and merge them into the container — reading order right, paragraph
/// breaks lost; docling 2.108 avoids the case only because its detections
/// differ.
///
/// Here the stack is rebuilt top to bottom from the container's own lines
/// (grouped into runs between the contained regions) and the contained
/// regions' fitted boxes. Two neighbours join when the upper one's last line
/// runs on into the lower one: a line gap under 1.5 line heights, the line
/// full — starting at the stack's left edge (an indent aside) and at least
/// 3/4 of its width, or too long for the lower one's first word to have fit
/// after it (a wrapped line fills the measure; a run-in title, a label or a
/// centred line does not) — and not ending a sentence
/// (`.:;!?`), the lower one `text`. A joined group with a contained region grows that
/// region over the group (two contained regions in one group: the first
/// takes the group, the other goes); a group of container lines alone
/// becomes a `text` region of its own. The container itself goes.
/// Deliberate divergence from docling's merge: the paragraphs survive. Only
/// a stack is resolved — each contained region at least half the
/// container's width or a paragraph's wrapped last line (one line at the
/// stack's left edge, directly under a full container line, no other
/// contained region beside it: #1107), and no container line beside one —
/// so a box over two columns or a side-by-side layout is left to cell
/// ownership as before.
///
/// First, though, the container's lines that lie mostly inside a contained
/// region go back to it (#1414): a container left with nothing was only a
/// box over whole paragraphs whose edge lines it had taken, and is dropped
/// with the paragraphs intact.
fn split_text_containers(regions: &mut Vec<Region>, cells: &[TextCell]) {
    type Bx = (f32, f32, f32, f32);
    let union = |a: Bx, b: Bx| -> Bx { (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)) };
    let owned = assign_cells(regions, cells);
    // Cells grouped into lines by vertical overlap, top to bottom: each
    // line's box and its text (cells left to right).
    let lines_of = |own: &[usize]| -> Vec<(Bx, String)> {
        let mut own = own.to_vec();
        own.sort_by(|&a, &b| cells[a].t.total_cmp(&cells[b].t));
        let mut lines: Vec<(Bx, Vec<usize>)> = Vec::new();
        for i in own {
            let c = &cells[i];
            let mid = 0.5 * (c.t + c.b);
            match lines.last_mut() {
                Some((b, members)) if mid >= b.1 && mid <= b.3 => {
                    *b = union(*b, (c.l, c.t, c.r, c.b));
                    members.push(i);
                }
                _ => lines.push(((c.l, c.t, c.r, c.b), vec![i])),
            }
        }
        lines
            .into_iter()
            .map(|(b, mut members)| {
                members.sort_by(|&a, &b| cells[a].l.total_cmp(&cells[b].l));
                let text: Vec<&str> = members.iter().map(|&i| cells[i].text.trim()).collect();
                (b, text.join(" "))
            })
            .collect()
    };
    let mut drop = vec![false; regions.len()];
    let mut grow: Vec<(usize, Bx)> = Vec::new();
    let mut added: Vec<Region> = Vec::new();
    for ci in 0..regions.len() {
        let c = &regions[ci];
        if c.label != "text" || c.score == 0.0 || drop[ci] || owned[ci].is_empty() {
            continue;
        }
        // Contained regulars that own cells.
        let contained: Vec<usize> = (0..regions.len())
            .filter(|&k| k != ci && !drop[k] && claims_cells(&regions[k]) && !owned[k].is_empty())
            .filter(|&k| {
                let r = &regions[k];
                inter(c, r.l, r.t, r.r, r.b) / area(r.l, r.t, r.r, r.b).max(1.0) > 0.8
            })
            .collect();
        if contained.is_empty() {
            continue;
        }
        // The container's cells that lie mostly inside a contained region
        // are that region's (#1414). The model's paragraph box often ends a
        // point or two short of its text — a long line reaches past its
        // right edge, the last line's descenders past its bottom — and the
        // box over the whole stack covers such a line completely, so by
        // best overlap (docling's rule, [`assign_cells`]) the container took
        // exactly those lines: the second and the last of one paragraph, the
        // last of the next, read as a paragraph of their own after the ones
        // they were cut out of (6 % of generated single-column pages).
        // docling merges the overlapping clusters afterwards and loses the
        // order the same way. Only regions that own cells take any back, so
        // a block the model also proposed line by line — boxes that won no
        // cell — stays one block, as docling reads it.
        let mut own_cells: Vec<usize> = Vec::new();
        let mut returned: Vec<Vec<usize>> = vec![Vec::new(); contained.len()];
        for &cell in &owned[ci] {
            let cl = &cells[cell];
            let ca = area(cl.l, cl.t, cl.r, cl.b).max(1.0);
            let home = contained
                .iter()
                .enumerate()
                .map(|(n, &k)| (n, inter(&regions[k], cl.l, cl.t, cl.r, cl.b) / ca))
                .filter(|&(_, ov)| ov > MOSTLY_INSIDE)
                .max_by(|a, b| a.1.total_cmp(&b.1));
            match home {
                Some((n, _)) => returned[n].push(cell),
                None => own_cells.push(cell),
            }
        }
        let boxes = |ls: &[(Bx, String)]| ls.iter().map(|l| l.0).reduce(union).expect("lines");
        let inner: Vec<(usize, Vec<(Bx, String)>)> = contained
            .iter()
            .zip(&returned)
            .map(|(&k, back)| {
                let mut own = owned[k].clone();
                own.extend(back);
                (k, lines_of(&own))
            })
            .collect();
        // Nothing of its own left: the container was only the lines cut out
        // of its paragraphs. They are whole again; the model's split stands.
        if own_cells.is_empty() {
            drop[ci] = true;
            for ((k, ls), back) in inner.iter().zip(&returned) {
                if !back.is_empty() {
                    grow.push((*k, boxes(ls)));
                }
            }
            continue;
        }
        let own_lines = lines_of(&own_cells);
        let inner_boxes: Vec<Bx> = inner.iter().map(|(_, ls)| boxes(ls)).collect();
        let stack = inner_boxes.iter().copied().fold(boxes(&own_lines), union);
        let width = (stack.2 - stack.0).max(1.0);
        // A contained box under half the stack's width reads as a column —
        // unless it is a paragraph's wrapped last line (#1107: `alias; using
        // definition from 'File Name'`, `assembly` on pp. 1783 / 1820): one
        // line, at the stack's left edge, directly under a full container
        // line, with no other contained box beside it. A container line
        // beside it is still a column (`beside` below).
        let wrapped_tail = |n: usize| -> bool {
            let (ls, b) = (&inner[n].1, inner_boxes[n]);
            let h = (ls[0].0 .3 - ls[0].0 .1).max(1.0);
            ls.len() == 1
                && b.0 - stack.0 < 2.0 * h
                && own_lines.iter().any(|(lb, _)| {
                    let gap = b.1 - lb.3;
                    gap > -0.25 * h
                        && gap < 1.5 * h
                        && lb.0 - stack.0 < 2.0 * h
                        && lb.2 - lb.0 >= 0.75 * width
                })
                && !inner_boxes
                    .iter()
                    .enumerate()
                    .any(|(m, o)| m != n && o.1 < b.3 && o.3 > b.1)
        };
        if (0..inner.len()).any(|n| {
            let b = inner_boxes[n];
            b.2 - b.0 < 0.5 * width && !wrapped_tail(n)
        }) {
            continue;
        }
        let beside = own_lines.iter().any(|(lb, _)| {
            let mid = 0.5 * (lb.1 + lb.3);
            inner_boxes.iter().any(|b| mid > b.1 && mid < b.3)
        });
        if beside {
            continue;
        }
        // Segments top to bottom: runs of container lines (`None`) and the
        // contained regions (`Some(index into inner)`), each with its box,
        // its first line's top and its last line (box, text).
        struct Seg {
            inner: Option<usize>,
            bx: Bx,
            label: &'static str,
            first: (Bx, String),
            last: (Bx, String),
        }
        let mut segs: Vec<Seg> = inner
            .iter()
            .enumerate()
            .map(|(n, (k, ls))| Seg {
                inner: Some(n),
                bx: inner_boxes[n],
                label: regions[*k].label,
                first: ls[0].clone(),
                last: ls.last().expect("lines").clone(),
            })
            .collect();
        let mut run: Option<Seg> = None;
        for (lb, text) in own_lines {
            let crossed = run
                .as_ref()
                .is_some_and(|r| inner_boxes.iter().any(|b| b.1 >= r.last.0 .1 && b.1 < lb.1));
            if crossed {
                segs.extend(run.take());
            }
            match run.as_mut() {
                Some(r) => {
                    r.bx = union(r.bx, lb);
                    r.last = (lb, text);
                }
                None => {
                    run = Some(Seg {
                        inner: None,
                        bx: lb,
                        label: "text",
                        first: (lb, text.clone()),
                        last: (lb, text),
                    })
                }
            }
        }
        segs.extend(run);
        segs.sort_by(|a, b| a.bx.1.total_cmp(&b.bx.1));
        let runs_on = |upper: &Seg, lower: &Seg| -> bool {
            let (lb, text) = &upper.last;
            let line_h = (lb.3 - lb.1).max(1.0);
            // The lower segment's first word, at its line's mean advance:
            // a line that wrapped early before a long token
            // (`System.Runtime.CompilerServices…`) is still full.
            let (nb, next) = &lower.first;
            let next_chars = next.chars().count().max(1) as f32;
            let word = next.split_whitespace().next().unwrap_or("");
            let word_w = (nb.2 - nb.0) * (word.chars().count() + 1) as f32 / next_chars;
            // Measured from the stack's left edge (a first-line indent
            // aside): a centred line — an affiliation over a long e-mail
            // address — is no wrapped line, however long the next word.
            let flush_left = lb.0 - stack.0 < 2.0 * line_h;
            let full = flush_left && (lb.2 - lb.0 >= 0.75 * width || lb.2 + word_w > stack.2);
            upper.label == "text"
                && lower.label == "text"
                && lower.bx.1 - lb.3 < 1.5 * line_h
                && full
                && !text.ends_with(['.', ':', ';', '!', '?'])
        };
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for n in 0..segs.len() {
            match groups.last_mut() {
                Some(g) if runs_on(&segs[*g.last().expect("group")], &segs[n]) => g.push(n),
                _ => groups.push(vec![n]),
            }
        }
        drop[ci] = true;
        for g in groups {
            let gbox = g.iter().map(|&n| segs[n].bx).reduce(union).expect("group");
            let mut hosts = g.iter().filter_map(|&n| segs[n].inner.map(|m| inner[m].0));
            match hosts.next() {
                Some(k) => {
                    grow.push((k, gbox));
                    for other in hosts {
                        drop[other] = true;
                    }
                }
                None => added.push(Region {
                    l: gbox.0,
                    t: gbox.1,
                    r: gbox.2,
                    b: gbox.3,
                    ..regions[ci].clone()
                }),
            }
        }
    }
    if !drop.iter().any(|&d| d) {
        return;
    }
    for (k, (l, t, r, b)) in grow {
        let g = &mut regions[k];
        (g.l, g.t, g.r, g.b) = (g.l.min(l), g.t.min(t), g.r.max(r), g.b.max(b));
    }
    let mut drop = drop.into_iter();
    regions.retain(|_| !drop.next().expect("aligned"));
    regions.extend(added);
}

/// How much of a container's cell a contained region must hold to take it
/// back ([`split_text_containers`], #1414): most of it. The lines a model box
/// cuts through are held at 0.75–0.99 (a few points of the line's width or
/// height outside); a line of a neighbouring paragraph or column at 0.
const MOSTLY_INSIDE: f32 = 0.5;

/// docling's regular-cluster refinement after cell assignment
/// (`LayoutPostprocessor._process_regular_clusters`, #419), run once the page's
/// cells are final and before reading order:
///
/// 1. every regular region's box becomes the union of the cells it claimed
///    (`_adjust_cluster_bboxes` — a regular cluster's bbox *is* its cells'
///    bbox; a table's is the union with the model box, and pictures keep
///    theirs, so neither is touched here);
/// 2. a regular region that claimed no cell is dropped (`keep_empty_clusters`
///    is off; a `formula` is kept, as upstream keeps it);
/// 3. an orphan text region (`score == 0.0`, from [`add_orphan_regions`]) that
///    now sits > 0.8 inside another regular region's fitted box is folded into
///    it (`_remove_overlapping_clusters` at containment 0.8, the larger box
///    winning the group) — up to three rounds, like upstream's loop.
///
/// Why it matters: the layout model's box can end partway through a line. That
/// line fails the 0.2 claim and becomes an orphan — recoverable — but the
/// *model* box still overlaps the orphan's line by a few points, so the
/// reading-order graph, which links only strictly-above pairs, gets no edge
/// between them and may emit the next paragraph first, stranding the line
/// after the paragraph it belongs in (1540 of 6050 text blocks on the #419
/// book began mid-sentence). Fitted to its cells, the box ends on a line
/// boundary and the orphan slots in between; an orphan the fitted box
/// swallows joins the paragraph outright. Cell assignment is untouched: a
/// region's fitted box contains every cell it claimed, so
/// [`region_texts_exclusive`] hands it the same cells afterwards.
///
/// A page with no cells yet (a scan before OCR) is left alone: dropping every
/// text region for want of cells would be wrong, and the OCR paths call this
/// again once the cells exist.
pub fn fit_regions_to_cells(regions: &mut Vec<Region>, cells: &[TextCell]) {
    if !cells.iter().any(|c| !c.text.trim().is_empty()) {
        return;
    }
    split_text_containers(regions, cells);
    // Each region's box as the model proposed it. docling's merge rounds
    // find a region's partners in an R-tree built once from the raw
    // clusters (`regular_index`, never updated): an orphan folds only into a
    // region whose *raw* box it touches, however far the fitted box has
    // grown — 2305.03393's Fig. 5 caption fits down over the `_` cells
    // under its last line (their ink boxes, below the baseline) that its
    // model box stops short of, and docling keeps them as items of their
    // own.
    let mut raw: Vec<(f32, f32, f32, f32)> = regions.iter().map(|r| (r.l, r.t, r.r, r.b)).collect();
    for _ in 0..3 {
        let owned = assign_cells(regions, cells);
        let mut fitted: Vec<Region> = Vec::with_capacity(regions.len());
        let mut fitted_raw: Vec<(f32, f32, f32, f32)> = Vec::with_capacity(regions.len());
        for ((r, own), &rb) in regions.iter().zip(&owned).zip(&raw) {
            if !claims_cells(r) {
                fitted.push(r.clone());
                fitted_raw.push(rb);
                continue;
            }
            if own.is_empty() {
                if r.label == "formula" {
                    fitted.push(r.clone());
                    fitted_raw.push(rb);
                }
                continue;
            }
            let mut f = r.clone();
            f.l = own
                .iter()
                .map(|&i| cells[i].l)
                .fold(f32::INFINITY, f32::min);
            f.t = own
                .iter()
                .map(|&i| cells[i].t)
                .fold(f32::INFINITY, f32::min);
            f.r = own
                .iter()
                .map(|&i| cells[i].r)
                .fold(f32::NEG_INFINITY, f32::max);
            f.b = own
                .iter()
                .map(|&i| cells[i].b)
                .fold(f32::NEG_INFINITY, f32::max);
            fitted.push(f);
            fitted_raw.push(rb);
        }
        let mut changed = fitted.len() != regions.len();
        // Fold orphans into the regular region whose fitted box holds them.
        let mut drop = vec![false; fitted.len()];
        for i in 0..fitted.len() {
            let o = &fitted[i];
            if !(o.score == 0.0 && o.label == "text") {
                continue;
            }
            let oa = area(o.l, o.t, o.r, o.b).max(1.0);
            let mut best: Option<(usize, f32)> = None;
            for (j, r) in fitted.iter().enumerate() {
                if j == i || drop[j] || r.score == 0.0 || !claims_cells(r) {
                    continue;
                }
                let (rl, rt, rr, rb) = fitted_raw[j];
                if rr.min(o.r) < rl.max(o.l) || rb.min(o.b) < rt.max(o.t) {
                    continue;
                }
                let ov = inter(r, o.l, o.t, o.r, o.b) / oa;
                if ov > 0.8 && best.is_none_or(|(_, b)| ov > b) {
                    best = Some((j, ov));
                }
            }
            if let Some((j, _)) = best {
                let (l, t, r, b) = (o.l, o.t, o.r, o.b);
                let host = &mut fitted[j];
                host.l = host.l.min(l);
                host.t = host.t.min(t);
                host.r = host.r.max(r);
                host.b = host.b.max(b);
                drop[i] = true;
                changed = true;
            }
        }
        let mut keep = drop.iter().map(|&d| !d);
        fitted_raw.retain(|_| keep.next().expect("aligned"));
        let mut drop = drop.into_iter();
        fitted.retain(|_| !drop.next().expect("aligned"));
        *regions = fitted;
        raw = fitted_raw;
        if !changed {
            break;
        }
    }
}

/// Whether a line's last word, which ends in a hyphen, and the next line's
/// first are the halves of a compound (`Sales-Forecasting-` / `Plattform`):
/// the next opens with a capital and goes on in lowercase, which a word
/// broken by a hyphenation rule never does (`INFOR-` / `MATION`).
fn compound(after: &[String]) -> bool {
    after.first().is_some_and(|w| {
        let mut c = w.chars();
        c.next().is_some_and(char::is_uppercase) && c.next().is_some_and(char::is_lowercase)
    })
}

/// Join a prefiltered cell list into the region's text (docling's
/// `sanitize_text` over the sanitizer's cell order).
fn cells_text(inside: Vec<&TextCell>) -> String {
    let mut t = cells_text_keep_wrap(inside);
    if t.ends_with('\u{ad}') {
        t.pop();
    }
    t
}

/// [`cells_text`] keeping a trailing soft hyphen (see [`clean_text_keep_wrap`]).
fn cells_text_keep_wrap(inside: Vec<&TextCell>) -> String {
    // docling orders a cluster's cells by their docling-parse cell index
    // alone (`LayoutPostprocessor._sort_cells`: `sorted(cells, key=c.index)`)
    // — the sanitizer's output order, which our `cells` slice already is.
    // No geometric re-sort: normal_4pages' big section numerals paint
    // *after* their heading text, and docling's `## 들어가며 1` (numeral
    // last) only falls out of pure index order — a band sort dragged the
    // numeral to the front. The overlap-grouped line restore this replaced
    // measured strictly worse on the corpus (it fixed nothing the index
    // order broke, and broke the numerals).
    let joined = {
        // docling's `PageAssembleModel.sanitize_text`, ported verbatim over the
        // parse-index-ordered lines: append a separating space to a line —
        // unless it ends with `-`. A dash-ending line whose last word and the
        // next line's first word are both alphanumeric is a wrapped word: the
        // dash is dropped and the lines fuse (`platforms-` + `reflects` →
        // `platformsreflects`) — unless that last word is one character or
        // the next line opens on a digit (docling#4387: `n-` + `octanal` →
        // `n-octanal`, `pp. 545-` + `561` → `545-561`). Any other
        // dash-ending line — e.g. the *bare* `-` cell a superscript ORCID or an
        // inline `–` bullet splits off (its word list is empty, so the fuse
        // test fails) — keeps its dash and still takes no trailing space:
        // `[0000` `-` `0002` joins as docling's `[0000 -0002`, and the OTSL
        // list's `-` + `"C" cell -` + `a new table cell` collapses to
        // `-"C" cell a new table cell`. Our cells still carry the raw dash
        // family (docling-parse normalizes to `-` before this; clean_text does
        // it after), so the endswith test matches them all.
        let texts: Vec<&str> = inside
            .iter()
            .map(|c| c.text.trim())
            // Skip whitespace-only cells (a justified line's trailing space
            // glyph): an empty line would double the separator.
            .filter(|t| !t.is_empty())
            .collect();
        // docling's `\b[\w]+\b` words of a line: runs of letters, digits
        // and `_`.
        let words = |s: &str| {
            s.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .filter(|w| !w.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let alnum = |w: &str| w.chars().all(char::is_alphanumeric);
        let mut out = String::new();
        for (i, t) in texts.iter().enumerate() {
            if i > 0 {
                let prev = texts[i - 1];
                let dashish = matches!(
                    prev.chars().last(),
                    Some(
                        '-' | '\u{2010}'
                            | '\u{2011}'
                            | '\u{2012}'
                            | '\u{2013}'
                            | '\u{2014}'
                            | '\u{2015}'
                            | '\u{2212}'
                    )
                );
                // docling#4052 (2.122): a dash only splits a word when it is
                // *attached* to one — the character before it is alphanumeric.
                // A dash that follows whitespace (a separator dash, a bullet
                // marker, a wrapped `-prefixed` token, the bare `-` cell an
                // ORCID splits off) is a literal character: it is kept and the
                // lines join with the ordinary space.
                let attached = prev.chars().rev().nth(1).is_some_and(char::is_alphanumeric);
                if dashish && attached && starts_with_conjunction(t) {
                    // `Warte-` / `und Behaltefristen`: an elliptical compound
                    // keeps its dash and the line break's space (#920).
                    out.push(' ');
                } else if dashish && attached {
                    // docling#4387: a hyphen no hyphenation rule could have
                    // placed belongs to the word and stays — after a
                    // one-character token (`n-` / `octanal`) or before a
                    // continuation opening on a digit (`15137-` / `15145`,
                    // `6-methyl-` / `5-hepten-2-one`) — or after an uppercase
                    // abbreviation with a lowercase continuation (docling#5498:
                    // `DNA-` / `binding`, `EØS-` / `rettslige`; `INFOR-` /
                    // `MATION` still fuses).
                    let (pw, nw) = (words(prev), words(t));
                    let abbrev = pw
                        .last()
                        .and_then(|w| w.chars().next_back())
                        .is_some_and(char::is_uppercase)
                        && nw
                            .first()
                            .and_then(|w| w.chars().next())
                            .is_some_and(char::is_lowercase);
                    let fuses = pw.last().is_some_and(|w| alnum(w) && w.chars().count() > 1)
                        && nw.first().is_some_and(|w| {
                            alnum(w) && !w.chars().next().is_some_and(|c| c.is_ascii_digit())
                        })
                        && !abbrev
                        && !(STRUCTURED_PAGE.with(|k| k.get()) && compound(&nw));
                    if fuses {
                        out.pop(); // wrapped word: fuse without the dash
                    }
                    // an attached dash never takes a separating space
                } else {
                    out.push(' ');
                }
            }
            out.push_str(t);
        }
        out
    };
    clean_text_keep_wrap(&joined)
}

/// Tighten the spaces pdfium leaves around tight punctuation in a code line
/// (`console .log` → `console.log`, `add (3 , 5)` → `add(3, 5)`), matching
/// docling-parse's source spacing.
fn tighten_code_punct(s: &str) -> String {
    s.replace(" .", ".")
        .replace(" ,", ",")
        .replace(" ;", ";")
        .replace(" )", ")")
        .replace(" (", "(")
}

/// Assemble a **code** region's text with its line structure preserved.
///
/// Unlike [`region_text`] — which joins every cell with a single space, the right
/// thing for prose reflow — a code block's line breaks and indentation are
/// significant. The `code_cells` are already one physical source line each
/// (grouped space-glyph-only, so monospace runs keep their spacing), so this:
///
/// 1. groups the cells into vertical line bands and orders them top→bottom,
///    left→right;
/// 2. joins the lines with `\n` (rather than spaces), keeping the carriage
///    returns; and
/// 3. reconstructs each line's leading indentation from its left offset, in units
///    of the block's estimated monospace character width, so nesting survives.
///
/// Typography is normalized per line via [`clean_text`] (smart quotes, dashes,
/// ellipsis), which never merges lines. Returns an empty string if the region has
/// no code cells (the caller falls back to the prose text).
fn code_region_text(region: &Region, cells: &[TextCell]) -> String {
    let mut inside: Vec<&TextCell> = cells
        .iter()
        .filter(|c| {
            let ca = area(c.l, c.t, c.r, c.b).max(1.0);
            inter(region, c.l, c.t, c.r, c.b) / ca > 0.5
        })
        .filter(|c| !c.text.trim().is_empty())
        .collect();
    if inside.is_empty() {
        return String::new();
    }

    // Quantize the top edge into ~line bands (like `region_text`), then order the
    // cells by band (top→bottom) and, within a band, by left edge.
    let band = inside
        .iter()
        .map(|c| (c.b - c.t).abs())
        .fold(0.0f32, f32::max)
        .max(1.0);
    let line_of = |c: &TextCell| (c.t / band).round() as i64;
    inside.sort_by_key(|c| (line_of(c), (c.l * 10.0) as i64));

    // Estimate one monospace character's width (total ink width / total glyphs) to
    // convert a line's left offset into a count of leading spaces. Measured over
    // all lines so a single short line can't skew it.
    let (mut total_w, mut total_chars) = (0.0f32, 0usize);
    for c in &inside {
        let n = c.text.trim().chars().count();
        if n > 0 {
            total_w += (c.r - c.l).max(0.0);
            total_chars += n;
        }
    }
    let char_w = if total_chars > 0 {
        (total_w / total_chars as f32).max(1.0)
    } else {
        1.0
    };
    // The block's own left margin is the zero-indent baseline.
    let base_l = inside.iter().map(|c| c.l).fold(f32::INFINITY, f32::min);

    let mut lines: Vec<String> = Vec::new();
    let mut cur: Option<i64> = None;
    for c in &inside {
        // Tighten pdfium's spaced punctuation per line (on the trimmed content, so
        // the reconstructed leading indentation is never nibbled).
        let text = tighten_code_punct(&clean_text(c.text.trim()));
        if Some(line_of(c)) == cur {
            // A second cell sharing this band (rare — e.g. split columns): keep it
            // on the same source line, separated by a space.
            if let Some(last) = lines.last_mut() {
                last.push(' ');
                last.push_str(&text);
            }
            continue;
        }
        let indent = ((c.l - base_l) / char_w).round().max(0.0) as usize;
        lines.push(format!("{}{}", " ".repeat(indent), text));
        cur = Some(line_of(c));
    }
    lines.join("\n")
}

/// The height of the line a cell is, for clustering cells into rows and
/// columns: its box height — unless the box is taller than any line of that
/// text can be, when it is the line its characters account for.
///
/// A cell's box is as tall as the font's ascent and descent say, and some
/// faces inflate those far past the glyphs — 3117 / -2464, each line in a
/// 5.6 em box that overlaps the four lines around it (#1129). Taken at its
/// word, that height merged three or four lines of a table cell into one
/// "row" in top-edge order (the second line ahead of the first, whose bold
/// face has honest metrics) and would merge columns under 75 pt apart.
/// (Where the descriptor has a cap height, the parser scales such metrics
/// back as docling-parse does — the issue's Cambria is a 1.19 em box now,
/// `textparse::font_ascent_descent` — so this is for the face without one.)
///
/// Text averages about half an em per character, so [`LINE_PER_ADVANCE`]
/// mean advances is a normal line's height. A box over [`INFLATED_BOX`]
/// times that is the font's claim, not a line; every other box — the usual
/// 1.2-1.4 em — is used exactly as it is, so honest fonts cluster as before.
fn line_height(c: &TextCell) -> f32 {
    let box_h = (c.b - c.t).abs();
    let line = LINE_PER_ADVANCE * c.mean_advance();
    if box_h > INFLATED_BOX * line {
        line.max(1.0)
    } else {
        box_h.max(1.0)
    }
}

/// Where a cell's line starts, for putting cells in reading order: the box
/// top — or, for an inflated box ([`line_height`]), the top of the line
/// centred in it. Such a box starts well above its text (#1129's face:
/// 20 pt), so by box tops the second line of a cell came before a first
/// line set in a face with honest metrics.
fn line_top(c: &TextCell) -> f32 {
    let lh = line_height(c);
    if lh < (c.b - c.t).abs() {
        (c.t + c.b) / 2.0 - lh / 2.0
    } else {
        c.t
    }
}

/// How many mean character advances a line of text is tall: 2.5 of the
/// ~0.45-0.5 em a Latin face averages is 1.1-1.25 em, a line set solid to
/// lightly leaded.
const LINE_PER_ADVANCE: f32 = 2.5;

/// A box this many normal lines tall is an inflated one. An honest box is
/// 1.2-1.4 em against a normal line of 1.1-1.25 em, so 2 leaves every real
/// face alone (a cell of nothing but one narrow glyph aside, whose row is
/// decided by its centre either way); CJK text advances a full em and never
/// gets here.
const INFLATED_BOX: f32 = 2.0;

/// The text cells of a table region (the >50 %-inside rule), top line first.
fn table_line_cells<'a>(region: &Region, cells: &'a [TextCell]) -> Vec<&'a TextCell> {
    let mut inside: Vec<&TextCell> = cells
        .iter()
        .filter(|c| {
            let ca = area(c.l, c.t, c.r, c.b).max(1.0);
            inter(region, c.l, c.t, c.r, c.b) / ca > 0.5
        })
        .collect();
    inside.sort_by(|a, b| line_top(a).total_cmp(&line_top(b)));
    inside
}

/// [`table_line_cells`] clustered into the geometric grid's rows: consecutive
/// cells whose vertical centre is within ~0.7 line height of the row's first.
fn table_line_rows<'a>(inside: &[&'a TextCell]) -> Vec<(f32, Vec<&'a TextCell>)> {
    let mut rows: Vec<(f32, Vec<&TextCell>)> = Vec::new();
    for c in inside {
        let cyc = (c.t + c.b) / 2.0;
        let lh = line_height(c);
        if let Some((ryc, row)) = rows.last_mut() {
            if (cyc - *ryc).abs() < lh * 0.7 {
                row.push(c);
                continue;
            }
        }
        rows.push((cyc, vec![c]));
    }
    rows
}

/// Do the rows of a table's geometric grid ([`reconstruct_table`]) each sit
/// on one text line?
///
/// The grid has a row per text line, which is the table's row only where a
/// cell is one line. A table of wrapped cells is columns of text flowing on
/// their own — a bold heading, a blank line, a different size — and the grid
/// pairs whichever lines happen to pass within 0.7 of a line of each other:
/// on #1129's page, ten "rows" of a table that has two, four of them a third
/// of a line askew. Dense and regular, it passes
/// [`geometric_table_is_reliable`], which sees only the strings.
///
/// The cells of a real row share a baseline, so their centres agree to the
/// little that different faces' metrics differ; [`ROW_LINE_SLACK`] of a line
/// is past that. Meaningful on text-layer cells, whose boxes are exact — an
/// OCR line's box follows its ink and wobbles by more.
pub fn geometric_rows_share_lines(region: &Region, cells: &[TextCell]) -> bool {
    let inside = table_line_cells(region, cells);
    table_line_rows(&inside).iter().all(|(_, row)| {
        let centres = || row.iter().map(|c| (c.t + c.b) / 2.0);
        let spread =
            centres().fold(f32::NEG_INFINITY, f32::max) - centres().fold(f32::INFINITY, f32::min);
        let line = row
            .iter()
            .map(|c| line_height(c))
            .fold(f32::INFINITY, f32::min);
        spread <= ROW_LINE_SLACK * line
    })
}

/// How far apart, in line heights, the centres of one row's cells may be and
/// still be one line. Faces of one size on one baseline differ by ~0.05-0.15
/// (their ascent and descent are not symmetric alike); lines of independent
/// columns miss each other by anything up to half a line.
const ROW_LINE_SLACK: f32 = 0.25;

/// Reconstruct a table's grid geometrically from the text cells inside its
/// region: cluster cells into rows (by vertical centre) and columns (by clustered
/// left edges), then place each cell. A model-free stand-in for TableFormer that
/// recovers grid-aligned tables from the precise PDF text layer (it does not
/// resolve row/column spans).
pub fn reconstruct_table(region: &Region, cells: &[TextCell]) -> Vec<Vec<String>> {
    let inside = table_line_cells(region, cells);
    if inside.is_empty() {
        return Vec::new();
    }
    let rows = table_line_rows(&inside);

    // Columns: cluster left edges (merge those within a tolerance).
    let tol = {
        let mut hs: Vec<f32> = inside.iter().map(|c| line_height(c)).collect();
        hs.sort_by(f32::total_cmp);
        hs[hs.len() / 2].max(4.0) * 1.5
    };
    let mut lefts: Vec<f32> = inside.iter().map(|c| c.l).collect();
    lefts.sort_by(f32::total_cmp);
    let mut col_starts: Vec<f32> = Vec::new();
    for l in lefts {
        if col_starts.last().is_none_or(|&last| l - last > tol) {
            col_starts.push(l);
        }
    }
    let ncols = col_starts.len().max(1);
    let col_of = |l: f32| -> usize {
        col_starts
            .iter()
            .rposition(|&s| l + tol * 0.5 >= s)
            .unwrap_or(0)
            .min(ncols - 1)
    };

    let mut grid = Vec::with_capacity(rows.len());
    for (_, mut row) in rows {
        row.sort_by(|a, b| a.l.total_cmp(&b.l));
        let mut cols = vec![String::new(); ncols];
        for c in row {
            let ci = col_of(c.l);
            // Strip the wrap-hyphen control char so it never lands in a cell.
            let t = c.text.trim().replace(['\u{2}', '\u{ad}'], "");
            if cols[ci].is_empty() {
                cols[ci] = t;
            } else {
                cols[ci].push(' ');
                cols[ci].push_str(&t);
            }
        }
        grid.push(cols);
    }
    grid
}

/// Does the geometric reconstruction of a table look trustworthy enough to use
/// as-is, instead of paying for TableFormer?
///
/// [`reconstruct_table`] derives columns by clustering cell **left edges**. On a
/// clean grid that is exact, but when a column's entries are not left-aligned
/// (or the OCR boxes wobble) the clustering splits one real column into several,
/// and the result is a wide, mostly-empty grid — the "spurious empty columns"
/// failure TableFormer exists to fix.
///
/// Two symptoms separate the two cases, and both are properties of the grid
/// alone (no model needed):
/// * **density** — a real table is mostly full; a split-up one is mostly holes;
/// * **thin columns** — a column carrying at most one entry across several rows
///   is almost always a split artefact rather than a real column.
///
/// Deliberately conservative: it answers `true` only for grids that are plainly
/// well-formed, so the expensive path stays the default whenever there is doubt.
/// A caller that skips TableFormer on `true` trades no quality for the time.
pub fn geometric_table_is_reliable(rows: &[Vec<String>]) -> bool {
    let ncols = rows.iter().map(Vec::len).max().unwrap_or(0);
    // Fewer than two columns is not a grid this heuristic can vouch for: it is
    // exactly the shape a collapsed table takes, and TableFormer may recover
    // real structure from it.
    if rows.len() < 2 || ncols < 2 {
        return false;
    }
    let filled = |c: &String| !c.trim().is_empty();
    let total = rows.len() * ncols;
    let full = rows.iter().flatten().filter(|c| filled(c)).count();
    if (full as f32) < MIN_TABLE_FILL * total as f32 {
        return false;
    }
    // A column used by at most one row, when there are rows enough to tell.
    if rows.len() >= 3 {
        for ci in 0..ncols {
            let used = rows
                .iter()
                .filter(|r| r.get(ci).is_some_and(filled))
                .count();
            if used <= 1 {
                return false;
            }
        }
    }
    true
}

/// Share of a geometric grid's cells that must carry text for it to be trusted
/// without TableFormer. Chosen well above the density a left-edge split
/// produces (those land nearer a third) and below what a genuine table with a
/// few blank cells reaches.
const MIN_TABLE_FILL: f32 = 0.6;

/// The union bbox of the text cells assigned to a region (same >50%-overlap
/// rule as [`region_text`]), or `None` when no cell lands in it. docling's
/// LayoutPostprocessor shrinks a regular cluster's bbox to its cells, and the
/// enrichment crops are taken from that cell-tight box — cropping the raw
/// detector box instead hands the VLM surrounding chrome (e.g. the `Listing N:`
/// caption under a code block) that changes its output.
pub fn region_cell_bbox(region: &Region, cells: &[TextCell]) -> Option<[f32; 4]> {
    let mut bbox: Option<[f32; 4]> = None;
    for c in cells {
        let ca = area(c.l, c.t, c.r, c.b).max(1.0);
        if inter(region, c.l, c.t, c.r, c.b) / ca <= 0.5 {
            continue;
        }
        bbox = Some(match bbox {
            None => [c.l, c.t, c.r, c.b],
            Some([l, t, r, b]) => [l.min(c.l), t.min(c.t), r.max(c.r), b.max(c.b)],
        });
    }
    bbox
}

/// One region's enrichment-model result, produced by the pipeline's opt-in
/// passes (issue #76) and applied during assembly.
#[derive(Debug, Clone)]
pub enum Enrichment {
    /// DocumentPictureClassifier predictions, descending confidence.
    PictureClasses(Vec<PictureClass>),
    /// CodeFormulaV2 output for a `code` region: the rewritten source text and
    /// the `<_language_>` prefix (when the model emitted one).
    Code {
        language: Option<String>,
        text: String,
    },
    /// CodeFormulaV2 output for a `formula` region: the decoded LaTeX.
    Formula { latex: String },
}

/// Crop a region (page points, already expanded by the caller if needed) from
/// the rendered page image and resize it to `target_scale` pixels per point —
/// the enrichment-model equivalent of docling's
/// `page.get_image(scale=…, cropbox=…)`, sourced from the existing
/// [`crate::pdfium_backend::RENDER_SCALE`] render instead of a fresh pdfium
/// pass (the page bitmap is already the exact docling render at scale 2).
#[cfg(feature = "ml")]
pub fn crop_region_scaled(page: &PdfPage, bbox: [f32; 4], target_scale: f32) -> Option<RgbImage> {
    debug_assert!(
        !page.image_pending(),
        "a crop reached an unrendered page bitmap (#897)"
    );
    let s = page.scale;
    let [l, t, r, b] = bbox;
    let (iw, ih) = (page.image.width(), page.image.height());
    let x = (l * s).max(0.0) as u32;
    let y = (t * s).max(0.0) as u32;
    if x >= iw || y >= ih {
        return None;
    }
    let w = (((r - l.max(0.0)) * s) as u32).min(iw - x);
    let h = (((b - t.max(0.0)) * s) as u32).min(ih - y);
    if w == 0 || h == 0 {
        return None;
    }
    let crop = image::imageops::crop_imm(&page.image, x, y, w, h).to_image();
    // docling renders the crop at `target_scale` directly; from the scale-2
    // page render that is a resize to the same pixel geometry
    // (`round(width_points * scale)`, PIL's BICUBIC ≙ CatmullRom).
    let tw = ((w as f32 / s) * target_scale).round().max(1.0) as u32;
    let th = ((h as f32 / s) * target_scale).round().max(1.0) as u32;
    if (tw, th) == (w, h) {
        return Some(crop);
    }
    Some(image::imageops::resize(
        &crop,
        tw,
        th,
        image::imageops::FilterType::CatmullRom,
    ))
}

/// Resample `img` (rendered at `from` px/pt, covering `w_pt`×`h_pt` points)
/// to `to` px/pt — docling's `round(points * scale)` pixel geometry, PIL's
/// BICUBIC ≙ CatmullRom. Unchanged when the geometry already matches.
#[cfg(feature = "ocr-prep")]
fn rescale(img: RgbImage, w_pt: f32, h_pt: f32, to: f32) -> RgbImage {
    let tw = (w_pt * to).round().max(1.0) as u32;
    let th = (h_pt * to).round().max(1.0) as u32;
    if (tw, th) == img.dimensions() {
        return img;
    }
    image::imageops::resize(&img, tw, th, image::imageops::FilterType::CatmullRom)
}

/// Encode `img` as a PNG [`PictureImage`] rendered at `scale` px/pt.
#[cfg(feature = "ocr-prep")]
fn png_image(img: &RgbImage, scale: f32) -> Option<PictureImage> {
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png).ok()?;
    Some(PictureImage {
        mimetype: "image/png".into(),
        width: img.width(),
        height: img.height(),
        data: buf.into_inner(),
        dpi: PictureImage::dpi_for_scale(scale),
        display_size: None,
    })
}

/// The whole page render as docling's `PageItem.image` (#520): at `scale`
/// px/pt (`None` = the render's own), `None` when the page has no bitmap.
#[cfg(feature = "ocr-prep")]
pub fn page_image(page: &PdfPage, scale: Option<f32>) -> Option<PictureImage> {
    #[cfg(feature = "ml")]
    debug_assert!(
        !page.image_pending(),
        "a crop reached an unrendered page bitmap (#897)"
    );
    if page.image.width() == 0 || page.image.height() == 0 || page.scale <= 0.0 {
        return None;
    }
    let scale = scale.unwrap_or(page.scale);
    let img = rescale(page.image.clone(), page.width, page.height, scale);
    // A page un-rotated for inference (`PdfPage::unrotate`: a `/Rotate`d
    // scan, content the orientation probe found sideways) holds its bitmap
    // upright, while the page size and every `prov` box are emitted in
    // display space: the page image returns to that frame too (#1408), so it
    // is the page as a viewer shows it — docling's `PageItem.image` — and a
    // crop of it by an item's box is that item.
    use image::imageops::{rotate180, rotate270, rotate90};
    let img = match page.rotation {
        90 => rotate90(&img),
        180 => rotate180(&img),
        270 => rotate270(&img),
        _ => img,
    };
    png_image(&img, scale)
}

/// Crop a layout region from the rendered page image and encode it as PNG (the
/// figure bytes docling stores on a `PictureItem`). Region coordinates are page
/// points; the image is rendered at `page.scale` and resampled to `scale`
/// px/pt when one is given (docling's `images_scale`, #520). The image's `dpi`
/// is 72·scale (#519).
#[cfg(feature = "ocr-prep")]
fn crop_region(page: &PdfPage, region: &Region, scale: Option<f32>) -> Option<PictureImage> {
    // `use_embedded_picture_images` (#1007): the one safe image the region
    // holds, at its native size and docling's `dpi` of 72 — not resampled to
    // `images_scale`, which only sizes render crops (docling likewise).
    #[cfg(feature = "render")]
    if let Some(img) = crate::embedded::match_region(
        &page.embedded_images,
        &page.cells,
        [region.l, region.t, region.r, region.b],
    ) {
        return png_image(img, 1.0);
    }
    #[cfg(feature = "ml")]
    debug_assert!(
        !page.image_pending(),
        "a crop reached an unrendered page bitmap (#897)"
    );
    let s = page.scale;
    let (iw, ih) = (page.image.width(), page.image.height());
    let x = (region.l * s).max(0.0) as u32;
    let y = (region.t * s).max(0.0) as u32;
    if x >= iw || y >= ih {
        return None;
    }
    let w = (((region.r - region.l) * s) as u32).min(iw - x);
    let h = (((region.b - region.t) * s) as u32).min(ih - y);
    if w == 0 || h == 0 {
        return None;
    }
    let sub = image::imageops::crop_imm(&page.image, x, y, w, h).to_image();
    match scale {
        Some(to) if (to - s).abs() > f32::EPSILON => {
            // The crop's own point extent (the pixel box, back in points), so
            // the resampled geometry is `round(points * scale)`.
            let img = rescale(sub, w as f32 / s, h as f32 / s, to);
            png_image(&img, to)
        }
        _ => png_image(&sub, s),
    }
}

/// A `text` region that *says* it is a caption — `Table 5: …`, `Figure 2.
/// …`, `Fig. 3: …` — and sits right next to a graphic in reading order is one
/// (a docling.rs extension, `docs/PDF_CONFORMANCE.md`): the layout model
/// labels a long caption block `text` now and then (2206.01062's four-line
/// Table 5 caption: `text` 0.99 here, `caption` in docling's own run), and a
/// mislabelled caption stays a loose paragraph while its table goes
/// uncaptioned. The gate is the label's own pattern — the word, a number,
/// then `:` or `.` — so a paragraph that merely opens with `Table 5 shows`
/// is left alone, plus the geometry docling's matcher wants: the graphic is
/// the region's neighbour in reading order, overlaps it horizontally and
/// stands within 25 pt above or below. Relabelling before
/// [`pair_graphic_captions`] lets the regular matcher bind it.
fn promote_labelled_captions(regions: &mut [Region], cells: &[TextCell]) {
    let body: Vec<usize> = (0..regions.len())
        .filter(|&i| !is_skipped(regions[i].label))
        .collect();
    let mut promote = Vec::new();
    for (pos, &i) in body.iter().enumerate() {
        let r = &regions[i];
        if r.label != "text" || !is_caption_label(&region_text(r, cells)) {
            continue;
        }
        let beside = |g: &Region| {
            is_graphic(g.label) && g.r.min(r.r) - g.l.max(r.l) > 0.0 && {
                let gap = if r.t >= g.b {
                    r.t - g.b
                } else if g.t >= r.b {
                    g.t - r.b
                } else {
                    f32::MAX
                };
                gap <= 25.0
            }
        };
        let prev = pos.checked_sub(1).map(|p| &regions[body[p]]);
        let next = body.get(pos + 1).map(|&n| &regions[n]);
        if prev.is_some_and(beside) || next.is_some_and(beside) {
            promote.push(i);
        }
    }
    for i in promote {
        regions[i].label = "caption";
    }
}

/// `Table 5:`, `Figure 2.1.`, `Fig. 3:`, `Listing 4:` — a caption label: the
/// word, whitespace, a number (dotted or lettered: `2.1`, `3a`), then `:` or
/// `.`, as the publishers' styles print it. Case-sensitive on purpose.
fn is_caption_label(text: &str) -> bool {
    let t = text.trim_start();
    let Some(rest) = ["Table", "Figure", "Fig.", "Listing"]
        .iter()
        .find_map(|w| t.strip_prefix(w))
    else {
        return false;
    };
    let rest = rest.trim_start();
    if !rest.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    let num_end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
        .unwrap_or(rest.len());
    let num = rest[..num_end].trim_end_matches('.');
    let after = &rest[num.len()..];
    after.starts_with(':') || after.starts_with('.')
}

/// docling's `GRAPHIC_LABELS` (`reading_order_rb.py`): the elements a
/// `caption` can be attached to. `document_index` rides along as table-like
/// (#265) so an index's title binds the way a table's does.
fn is_graphic(label: &str) -> bool {
    is_table_like(label) || matches!(label, "picture" | "code")
}

/// docling's `_shortest_box_gap`: the shortest distance between two boxes,
/// 0 once they touch or overlap — along either axis whatever the union has
/// left over once both boxes are laid down, combined as the hypotenuse.
fn shortest_box_gap(a: &Region, b: &Region) -> f32 {
    let dx = ((a.r.max(b.r) - a.l.min(b.l)) - (a.r - a.l) - (b.r - b.l)).max(0.0);
    let dy = ((a.b.max(b.b) - a.t.min(b.t)) - (a.b - a.t) - (b.b - b.t)).max(0.0);
    dx.hypot(dy)
}

/// Pair each graphic (`picture`, `table`/`document_index`, `code`) with its
/// `caption` region (#265, #813): a port of docling's
/// `ReadingOrderPredictor._find_to_captions` — `_rank_caption_candidates` +
/// `_match_caption` — over the page's regions in reading order. Returns, per
/// region, the index of the caption it owns.
///
/// A caption reaches the graphics in the **unbroken run** of graphics on
/// either side of it in reading order — above *and* below (#813: the
/// geometric predecessor only looked below a picture, so a `Figure N:` label
/// printed above its figure never bound), never across intervening text, and
/// never across the gutter of a two-column page however close the boxes are.
/// The candidates rank by the gap each leaves on the page (nearest first,
/// equal gaps to the preceding graphic), not by position in the run.
/// Graphics are then matched to captions by augmenting paths rather than
/// best-first: a caption with a second choice gives way to one that has none,
/// so a figure between two captions and a figure with one do not end up
/// sharing the former while the latter stays orphaned.
///
/// Furniture (page headers/footers, form chrome) is not part of docling's
/// body-element sequence here, so it neither bonds nor breaks a run. The
/// matched caption is consumed from its own reading-order slot and rides on
/// its graphic — docling's `captions` ref: Markdown prints it before a
/// picture or table and after a code block, JSON emits the `$ref`, DocLang
/// the `<caption>`.
fn pair_graphic_captions(regions: &[Region]) -> Vec<Option<usize>> {
    let body: Vec<usize> = (0..regions.len())
        .filter(|&i| !is_skipped(regions[i].label))
        .collect();
    // `_rank_caption_candidates`: caption index → its graphics, nearest first.
    let mut captions: Vec<usize> = Vec::new();
    let mut preferred: Vec<Vec<usize>> = vec![Vec::new(); regions.len()];
    for (pos, &ci) in body.iter().enumerate() {
        if regions[ci].label != "caption" {
            continue;
        }
        let graphic = |&&i: &&usize| is_graphic(regions[i].label);
        let preceding = body[..pos].iter().rev().take_while(graphic);
        let following = body[pos + 1..].iter().take_while(graphic);
        // Tagged 0 preceding / 1 following so equal gaps go to the graphic
        // above; a stable sort keeps run order among equals on one side.
        let mut ranked: Vec<(f32, u8, usize)> = preceding
            .map(|&g| (shortest_box_gap(&regions[ci], &regions[g]), 0, g))
            .chain(following.map(|&g| (shortest_box_gap(&regions[ci], &regions[g]), 1, g)))
            .collect();
        ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        preferred[ci] = ranked.into_iter().map(|(_, _, g)| g).collect();
        captions.push(ci);
    }
    // `_match_caption`, caption by caption in reading order: graphic → caption.
    let mut matched: Vec<Option<usize>> = vec![None; regions.len()];
    for &caption in &captions {
        if let Some(next) = augment_caption_match(caption, &preferred, &matched) {
            matched = next;
        }
    }
    // Side-by-side figures (a docling.rs extension, `docs/PDF_CONFORMANCE.md`):
    // a row of pictures reads as a run of graphics followed (or preceded) by
    // the run of their captions, and upstream's run rule serves only the
    // first caption — for the others the caption before them breaks the run,
    // and docling leaves them loose. A caption still loose whose only
    // separation from a graphic run is other captions takes the nearest
    // unclaimed graphic of that run it sits under or over (horizontal
    // overlap, within three line heights — the old geometric rule).
    for (pos, &ci) in body.iter().enumerate() {
        let is_caption = |i: &usize| regions[*i].label == "caption";
        if !is_caption(&ci) || matched.contains(&Some(ci)) {
            continue;
        }
        let c = &regions[ci];
        let line_h = (c.b - c.t).abs().max(1.0);
        let graphic = |i: &usize| is_graphic(regions[*i].label);
        let before = body[..pos]
            .iter()
            .rev()
            .skip_while(|i| is_caption(i))
            .take_while(|i| graphic(i));
        let after = body[pos + 1..]
            .iter()
            .skip_while(|i| is_caption(i))
            .take_while(|i| graphic(i));
        let best = before
            .chain(after)
            .filter(|&&g| matched[g].is_none())
            .filter_map(|&g| {
                let p = &regions[g];
                let h_overlap = p.r.min(c.r) - p.l.max(c.l);
                let gap = (c.t - p.b).max(p.t - c.b); // below or above the graphic
                (h_overlap > 0.0 && gap > -line_h && gap < line_h * 3.0).then_some((g, gap))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((g, _)) = best {
            matched[g] = Some(ci);
        }
    }
    matched
}

/// docling's `_match_caption`: a new matching in which `caption` owns one of
/// its graphics, displacing an earlier caption when that one can rehouse
/// itself; `None` when no graphic can be freed up. The displacement chain is
/// walked on an explicit stack (it can grow as long as the page): each frame
/// is a claimant and the graphics it has left to try, and the moves in
/// `chain` take effect only once it reaches a graphic nobody holds. `seen`
/// keeps a chain from revisiting a graphic.
fn augment_caption_match(
    caption: usize,
    preferred: &[Vec<usize>],
    matched: &[Option<usize>],
) -> Option<Vec<Option<usize>>> {
    let mut seen = vec![false; matched.len()];
    // (claimant, next candidate to try) frames; (graphic, claimant) moves.
    let mut stack: Vec<(usize, usize)> = vec![(caption, 0)];
    let mut chain: Vec<(usize, usize)> = Vec::new();
    while let Some(frame) = stack.last_mut() {
        let (claimant, cursor) = *frame;
        let candidates = &preferred[claimant];
        let Some(off) = candidates[cursor..].iter().position(|&g| !seen[g]) else {
            // Out of options: undo the move that got here and let the
            // caption below resume its own search.
            stack.pop();
            chain.pop();
            continue;
        };
        let graphic = candidates[cursor + off];
        frame.1 = cursor + off + 1;
        seen[graphic] = true;
        chain.push((graphic, claimant));
        match matched[graphic] {
            None => {
                let mut next = matched.to_vec();
                for &(g, c) in &chain {
                    next[g] = Some(c);
                }
                return Some(next);
            }
            // The graphic is taken; let its caption look for another one.
            Some(holder) => stack.push((holder, 0)),
        }
    }
    None
}

/// Assemble one page from its (already overlap-resolved) layout regions and
/// text cells.
/// Normalize a layout region (page points, top-left origin) to DocLang's 0–511
/// location grid: `clamp(round(512 · coord / page_dim), 0, 511)`, per axis,
/// order `[x0, y0, x1, y1]`. Mirrors docling_core's
/// `_doclang_utils._create_location_tokens_for_bbox` (resolution 512) so the
/// emitted `<location>` tokens line up with the Python groundtruth. Our heron
/// cluster boxes match docling's to within ~1 grid unit; the residual (mainly
/// the aspect-ratio-stretch vs letterbox preprocessing difference) is absorbed
/// by the conformance harness's geometry tolerance.
fn norm_loc(region: &Region, page_w: f32, page_h: f32) -> [u16; 4] {
    let q = |v: f32, dim: f32| -> u16 {
        if dim <= 0.0 {
            return 0;
        }
        let g = (512.0 * (v as f64) / (dim as f64)).round() as i64;
        g.clamp(0, 511) as u16
    };
    [
        q(region.l, page_w),
        q(region.t, page_h),
        q(region.r, page_w),
        q(region.b, page_h),
    ]
}

/// `keep_table_regions` (#1371): add each layout table region the
/// tables-off path released as an *empty* table — docling's `TableItem`
/// with its label, page and box and no cells — to a page assembled
/// without it. The region's words were released to text items, assembled
/// exactly as without the flag; the table goes in front of the first item
/// whose box centre lies inside it (the region's own words), else in front
/// of the first item below its top, else last. Assembling the regions
/// themselves would move the words: a table in the reading order regroups
/// the text around and inside it.
pub fn insert_region_tables(nodes: &mut Vec<Node>, page: &PdfPage, tables: &[Region]) {
    for region in tables {
        let loc = norm_loc(region, page.width, page.height);
        let boxes: Vec<Option<[u16; 4]>> = nodes
            .iter()
            .map(|n| match n {
                Node::Located { location, .. } => Some(*location),
                _ => None,
            })
            .collect();
        let inside = |b: &[u16; 4]| {
            let (cx, cy) = ((b[0] + b[2]) / 2, (b[1] + b[3]) / 2);
            (loc[0]..=loc[2]).contains(&cx) && (loc[1]..=loc[3]).contains(&cy)
        };
        let at = boxes
            .iter()
            .position(|b| b.as_ref().is_some_and(inside))
            .or_else(|| boxes.iter().position(|b| b.is_some_and(|b| b[1] >= loc[1])))
            .unwrap_or(nodes.len());
        nodes.insert(
            at,
            located(
                loc,
                Node::Table(Table {
                    caption_parent: CaptionParent::Item,
                    document_index: region.label == "document_index",
                    ..Table::default()
                }),
            ),
        );
    }
}

/// Wrap a node in its layout provenance so the DocLang serializer emits the four
/// `<location>` tokens as the element's head (Markdown/JSON render `inner`
/// unchanged).
fn located(loc: [u16; 4], inner: Node) -> Node {
    Node::Located {
        location: loc,
        inner: Box::new(inner),
    }
}

/// Stamp the real 1-based page number onto a page's leading marker (see
/// [`assemble_page`], which emits it with `page_no: 0` because only the
/// document-level collector knows the true index — `--pages` windows shift it).
pub fn stamp_page_no(nodes: &mut [Node], page_no: usize) {
    if let Some(Node::PageInfo { page_no: p, .. }) = nodes.first_mut() {
        *p = page_no;
    }
}

/// Text-layer path only (#984): put a page's running head back first. With no
/// layout model nothing is labelled `page_header`, and docling's rule-based
/// reading order treats a short line far to one side (the EU Official
/// Journal's right-aligned `02014R0537 — DE — … — 7`) as a separate head of
/// its own: the body column under the left-hand `▼B` marker is read through
/// first and the header lands at the end of its own page — in the text
/// export, after the page's body and ahead of the next page's. The line that
/// lies entirely above every other cell of the page is the first thing on it
/// whatever the graph says, so it is moved to the front of the page's nodes
/// (after the page marker). Pages whose top line is already first (the usual
/// case) and pages whose top line shares its rows with other text (columns)
/// are untouched.
pub fn float_running_head(nodes: &mut [Node], cells: &[TextCell]) {
    let mut lines = cells.iter().filter(|c| !c.text.trim().is_empty());
    let Some(first) = lines.next() else { return };
    let mut top = first;
    let mut rest_t = f32::INFINITY;
    for c in lines {
        if c.t < top.t {
            rest_t = rest_t.min(top.t);
            top = c;
        } else {
            rest_t = rest_t.min(c.t);
        }
    }
    if top.b > rest_t {
        return;
    }
    let key = |t: &str| -> String { t.chars().filter(|c| c.is_alphanumeric()).collect() };
    let want = key(&clean_text(&top.text));
    if want.is_empty() {
        return;
    }
    let body = usize::from(matches!(nodes.first(), Some(Node::PageInfo { .. })));
    // Read as a heading (`crate::structure`), and already first: a later line
    // that says the same is not it.
    let is_heading = |n: &Node| match n {
        Node::Located { inner, .. } => matches!(**inner, Node::Heading { .. }),
        n => matches!(n, Node::Heading { .. }),
    };
    if nodes.get(body).is_some_and(is_heading) {
        return;
    }
    let Some(at) = nodes
        .iter()
        .position(|n| as_paragraph(n).is_some_and(|t| key(t) == want))
    else {
        return;
    };
    // A margin page number already floated to the front (`is_page_number`,
    // docling parity) keeps the first slot.
    let numbered = nodes.get(body).and_then(as_paragraph).is_some_and(|t| {
        let t = t.trim();
        !t.is_empty() && t.chars().all(|c| c.is_ascii_digit())
    });
    if !numbered && at > body && !nodes[body..at].iter().all(is_merge_trailer) {
        nodes[body..=at].rotate_right(1);
    }
}

/// A dense table grid plus its first-class cells (#240): `rows` is the text
/// grid every serializer renders (spans replicate their anchor's text);
/// `cells` are the docling-parity per-cell records (text, page-point bbox,
/// span rectangle, OTSL header roles). Produced by the TableFormer paths
/// (`tf_core`); lives in this always-compiled module so the pure-text (wasm
/// `pdf-text`) build sees the type.
#[derive(Clone, Debug)]
pub struct TableGrid {
    pub rows: Vec<Vec<String>>,
    pub cells: Vec<docling_core::TableCell>,
}

/// docling's `_RICH_CELL_PICTURE_COVERAGE_THRESHOLD`.
const RICH_CELL_PICTURE_COVERAGE: f32 = 0.8;

/// docling `ReadingOrderModel._match_table_pictures` (#3906, 2.118.1): every
/// picture ≥ 80 % inside a TableFormer-structured table on the page is matched
/// to the cell covering it, and returned per table as `cell index → pictures`.
/// A picture that pairs with a caption stays a standalone figure (upstream
/// would nest it and lose the caption; keeping the caption is the better
/// failure). Tables without first-class cells (geometric fallback) have no cell
/// boxes to match against and nest nothing.
fn match_table_pictures(
    regions: &[Region],
    table_rows: &[Option<TableGrid>],
    caption_for: &[Option<usize>],
) -> std::collections::HashMap<usize, Vec<(usize, Vec<usize>)>> {
    let mut out: std::collections::HashMap<usize, Vec<(usize, Vec<usize>)>> =
        std::collections::HashMap::new();
    for (p, pic) in regions.iter().enumerate() {
        if pic.label != "picture" || caption_for.get(p).is_some_and(Option::is_some) {
            continue;
        }
        let pa = area(pic.l, pic.t, pic.r, pic.b).max(1.0);
        let mut best: Option<(f32, usize, usize)> = None; // (coverage, table, cell)
        for (t, tbl) in regions.iter().enumerate() {
            if !is_table_like(tbl.label) {
                continue;
            }
            // A grid no word landed in is docling's empty table (upstream's
            // cells come from the word matches, so it has none to nest a
            // picture in): the picture stays standalone. Matched to a blank
            // cell it was consumed, and the empty table then dropped it.
            let Some(grid) = table_rows
                .get(t)
                .and_then(Option::as_ref)
                .filter(|g| g.rows.iter().flatten().any(|c| !c.trim().is_empty()))
            else {
                continue;
            };
            if inter(pic, tbl.l, tbl.t, tbl.r, tbl.b) / pa < RICH_CELL_PICTURE_COVERAGE {
                continue;
            }
            if let Some((cov, cell)) = match_picture_to_cell(pic, &grid.cells) {
                if best.is_none_or(|(b, _, _)| cov > b) {
                    best = Some((cov, t, cell));
                }
            }
        }
        if let Some((_, t, cell)) = best {
            let entry = out.entry(t).or_default();
            match entry.iter_mut().find(|(c, _)| *c == cell) {
                Some((_, pics)) => pics.push(p),
                None => entry.push((cell, vec![p])),
            }
        }
    }
    out
}

/// docling `_match_picture_to_table_cell`: among the cells covering ≥ 80 % of
/// the picture, prefer the one at the picture's inferred grid position (the
/// row / column whose median cell center is nearest the picture's center —
/// cell boxes can overlap across logical rows and columns), else the best
/// coverage. Returns `(coverage, cell index)`.
fn match_picture_to_cell(pic: &Region, cells: &[docling_core::TableCell]) -> Option<(f32, usize)> {
    let pa = area(pic.l, pic.t, pic.r, pic.b).max(1.0);
    let cover = |b: &[f32; 4]| inter(pic, b[0], b[1], b[2], b[3]) / pa;
    let eligible: Vec<(f32, usize)> = cells
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let b = c.bbox.as_ref()?;
            let cov = cover(b);
            (cov >= RICH_CELL_PICTURE_COVERAGE).then_some((cov, i))
        })
        .collect();
    if eligible.is_empty() {
        return None;
    }
    let mut row_centers: std::collections::BTreeMap<usize, Vec<f32>> = Default::default();
    let mut col_centers: std::collections::BTreeMap<usize, Vec<f32>> = Default::default();
    for c in cells {
        let Some(b) = c.bbox.as_ref() else { continue };
        for r in c.start_row..c.start_row + c.row_span {
            row_centers.entry(r).or_default().push((b[1] + b[3]) / 2.0);
        }
        for k in c.start_col..c.start_col + c.col_span {
            col_centers.entry(k).or_default().push((b[0] + b[2]) / 2.0);
        }
    }
    let median = |v: &mut Vec<f32>| -> f32 {
        v.sort_by(f32::total_cmp);
        let n = v.len();
        if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) / 2.0
        }
    };
    let (px, py) = ((pic.l + pic.r) / 2.0, (pic.t + pic.b) / 2.0);
    let nearest = |centers: &mut std::collections::BTreeMap<usize, Vec<f32>>, target: f32| {
        centers
            .iter_mut()
            .map(|(&i, v)| (i, (median(v) - target).abs()))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    };
    let row = nearest(&mut row_centers, py);
    let col = nearest(&mut col_centers, px);
    let logical: Vec<(f32, usize)> = eligible
        .iter()
        .copied()
        .filter(|&(_, i)| {
            let c = &cells[i];
            row.is_some_and(|r| c.start_row <= r && r < c.start_row + c.row_span)
                && col.is_some_and(|k| c.start_col <= k && k < c.start_col + c.col_span)
        })
        .collect();
    let pool = if logical.is_empty() {
        &eligible
    } else {
        &logical
    };
    // Python's `max` over `(coverage, cell_index, cell)` tuples: highest
    // coverage, ties to the higher index.
    pool.iter()
        .copied()
        .max_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
}

/// The DocLang structure overlay derived from first-class cells: span
/// continuations (`lcel`/`ucel`/`xcel`) and per-cell header roles, so the
/// PDF path's DCLX carries real spans instead of a flat grid.
fn structure_from_cells(
    cells: &[docling_core::TableCell],
    nrows: usize,
    ncols: usize,
) -> docling_core::TableStructure {
    let grid = || vec![vec![false; ncols]; nrows];
    let mut col_cont = grid();
    let mut row_cont = grid();
    let mut row_header = grid();
    let mut col_header = grid();
    for c in cells {
        for r in c.start_row..(c.start_row + c.row_span).min(nrows) {
            for k in c.start_col..(c.start_col + c.col_span).min(ncols) {
                col_cont[r][k] = k > c.start_col;
                row_cont[r][k] = r > c.start_row;
                row_header[r][k] = c.row_header;
                col_header[r][k] = c.column_header;
            }
        }
    }
    docling_core::TableStructure {
        header_row: Vec::new(),
        col_continuation: col_cont,
        row_continuation: row_cont,
        row_header,
        col_header,
    }
}

pub fn assemble_page(
    page: &PdfPage,
    mut regions: Vec<Region>,
    table_rows: &[Option<TableGrid>],
    enrichments: &[Option<Enrichment>],
    // Picture-crop scale in px/pt (docling's `images_scale`, #520); `None`
    // keeps the page render's own scale.
    picture_scale: Option<f32>,
) -> (Vec<Node>, Vec<(String, String)>) {
    // Without pixels (the text-layer-only wasm build) no picture is cropped.
    #[cfg(not(feature = "ocr-prep"))]
    let _ = picture_scale;
    let _typography = TypographyScope::set(page.keep_typography);
    let mut nodes: Vec<Node> = Vec::new();
    // Every page opens with an invisible page marker carrying its size in
    // points — what the JSON export needs to build docling's `pages` map and
    // denormalize the 0–511 `<location>` grid into point bboxes (#171). The
    // page *number* is stamped by the document-level collector (which knows
    // the real 1-based index, `--pages` windows included); every serializer
    // except JSON skips the marker, so Markdown/DocLang stay byte-identical.
    nodes.push(Node::PageInfo {
        page_no: 0,
        width: page.width,
        height: page.height,
    });
    // Recover this page's hyperlinks (anchor-precise pairs for strict
    // Markdown; whole-item docling-parity links are baked below and their
    // pairs dropped from this list so strict output doesn't double-wrap).
    let mut links = resolve_link_anchors(page);
    // Lines with a drawn checkbox square in front become checkbox items (#609).
    split_checkbox_lines(&mut regions, &page.cells, &page.checkboxes);
    // Pair each region with its precomputed TableFormer grid and enrichment
    // (indexed by original order) and order by reading order together, so they
    // stay aligned.
    // A picture's children (docling's `_set_cluster_children`: the regulars
    // > 80 % inside it) are not page elements — they leave the reading order
    // here and ride with their picture, to be written under it in the JSON.
    let parents = picture_parents(&regions);
    let mut kids: Vec<Vec<Region>> = vec![Vec::new(); regions.len()];
    let mut top: Vec<(usize, Region)> = Vec::with_capacity(regions.len());
    for (i, (r, parent)) in regions.into_iter().zip(parents).enumerate() {
        match parent {
            Some(p) => kids[p].push(r),
            None => top.push((i, r)),
        }
    }
    // docling's assembly order of the regions — what its reading-order
    // predictor knows as `cid` (#424) — before they are shuffled.
    let top_regions: Vec<Region> = top.iter().map(|(_, r)| r.clone()).collect();
    let cids = cluster_cids(&top_regions, &page.cells);
    type RegionItem = (Region, Option<TableGrid>, Option<Enrichment>, Vec<Region>);
    let mut items: Vec<RegionItem> = top
        .into_iter()
        .map(|(i, r)| {
            (
                r,
                table_rows.get(i).cloned().flatten(),
                enrichments.get(i).cloned().flatten(),
                std::mem::take(&mut kids[i]),
            )
        })
        .collect();
    let separators = page_separators(page, &top_regions);
    // Ordered by stand-ins, so an OCR page can be ordered by its levelled
    // rows while every region keeps the box it was read at.
    let (stand_ins, cids) = match page.ocr_read {
        true => level_orphan_rows(top_regions, cids, page.width),
        false => (top_regions, cids),
    };
    let mut order: Vec<(usize, Region)> = stand_ins.into_iter().enumerate().collect();
    order_with_containers(
        &mut order,
        &cids,
        page.width,
        page.height,
        &separators,
        |it| &it.1,
    );
    items = order.iter().map(|&(i, _)| items[i].clone()).collect();
    // Float a margin page number to the front of reading order (docling parity:
    // right_to_left_02's bottom `11` is its first item). Stable, so everything
    // else keeps its order; no-op on pages without such a region.
    let page_h = page.height;
    items.sort_by_key(|(r, _, _, _)| !is_page_number(r, &page.cells, page_h));
    let table_rows: Vec<Option<TableGrid>> = items.iter().map(|(_, t, _, _)| t.clone()).collect();
    let enrichments: Vec<Option<Enrichment>> = items.iter().map(|(_, _, e, _)| e.clone()).collect();
    let mut picture_children: Vec<Vec<Region>> = items
        .iter_mut()
        .map(|it| std::mem::take(&mut it.3))
        .collect();
    let mut regions: Vec<Region> = items.into_iter().map(|(r, _, _, _)| r).collect();
    promote_labelled_captions(&mut regions, &page.cells);
    // Children in docling's `_sort_clusters(mode="id")` order: first source
    // cell, then top, then left.
    for kids in picture_children.iter_mut().filter(|k| k.len() > 1) {
        let rank = cluster_cids(kids, &page.cells);
        let mut ranked: Vec<(usize, Region)> = rank.into_iter().zip(kids.drain(..)).collect();
        ranked.sort_by_key(|(k, _)| *k);
        kids.extend(ranked.into_iter().map(|(_, r)| r));
    }
    // docling's `_find_to_captions` (#265, #813): each graphic claims its
    // caption by reading-order adjacency and gap; the caption is consumed
    // from its own slot and re-emitted with the graphic (before a picture or
    // table, after a code block, as docling renders a `captions` ref).
    let graphic_caption_for = pair_graphic_captions(&regions);
    let only = |pred: fn(&str) -> bool| -> Vec<Option<usize>> {
        regions
            .iter()
            .zip(&graphic_caption_for)
            .map(|(r, c)| c.filter(|_| pred(r.label)))
            .collect()
    };
    let caption_for = only(|l| l == "picture");
    let code_caption_for = only(|l| l == "code");
    let table_caption_for = only(is_table_like);
    let mut consumed = vec![false; regions.len()];
    for ci in graphic_caption_for.iter().flatten() {
        consumed[*ci] = true;
    }
    // Pictures inside a table become rich-cell content (docling#3906, 2.118.1):
    // the picture is nested in the cell it covers and not emitted standalone.
    let rich_cell_pictures = match_table_pictures(&regions, &table_rows, &caption_for);
    for (_, pics) in rich_cell_pictures.values().flatten() {
        for &p in pics {
            consumed[p] = true;
        }
    }
    // A code block's language label (`XML`, `C#`, …) is chrome, not content — the
    // detector emits it as its own region above the code; consume it.
    for (i, is_label) in code_language_labels(&regions, &page.cells)
        .into_iter()
        .enumerate()
    {
        if is_label {
            consumed[i] = true;
        }
    }

    // docling `ReadingOrderPredictor.predict_merges`: join a text fragment with a
    // following text fragment strictly to its right (an author column that wraps
    // into the next, a paragraph continuing in the next column) into one block —
    // the intra-page half of docling's reading-order merges (cross-page
    // continuations stay with [`merge_continuations`]). Already-consumed regions
    // (paired captions, code labels) are excluded.
    // Exclusive docling cell assignment: computed once for the ordered region
    // list and reused for every serialization below, so a cell can never render
    // in two regions. The picture children take part (docling assigns cells to
    // every regular cluster before it nests any); their texts are split off.
    let with_children: Vec<Region> = regions
        .iter()
        .chain(picture_children.iter().flatten())
        .cloned()
        .collect();
    let mut region_texts: Vec<String> = region_texts_keep_wrap(&with_children, &page.cells);
    // A trailing soft hyphen marks a word split across the line break; only a
    // plain paragraph hands it on to `merge_continuations` (#919).
    let wraps: Vec<bool> = region_texts
        .iter_mut()
        .map(|t| t.ends_with('\u{ad}') && t.pop().is_some())
        .collect();
    let mut kid_texts = region_texts.split_off(regions.len()).into_iter();
    let child_texts: Vec<Vec<String>> = picture_children
        .iter()
        .map(|k| kid_texts.by_ref().take(k.len()).collect())
        .collect();
    let is_text: Vec<bool> = regions
        .iter()
        .enumerate()
        .map(|(i, r)| r.label == "text" && !consumed[i])
        .collect();
    let is_skip: Vec<bool> = regions
        .iter()
        .enumerate()
        .map(|(i, r)| {
            consumed[i]
                || matches!(
                    r.label,
                    "page_header" | "page_footer" | "table" | "picture" | "caption" | "footnote"
                )
        })
        .collect();
    let boxes: Vec<(f32, f32, f32, f32)> = regions.iter().map(|r| (r.l, r.t, r.r, r.b)).collect();
    if docling_core::env::flag("DOCLING_RS_DEBUG_MERGES") {
        for (i, r) in regions.iter().enumerate() {
            eprintln!(
                "MRG {i:2} {} text={} skip={} [{:.0},{:.0},{:.0},{:.0}] {:?}",
                r.label,
                is_text[i],
                is_skip[i],
                r.l,
                r.t,
                r.r,
                r.b,
                region_texts[i].chars().take(40).collect::<String>()
            );
        }
    }
    let mut merge_suffix: Vec<String> = vec![String::new(); regions.len()];
    for (head, children) in crate::reading_order::predict_merges(
        &boxes,
        &region_texts,
        &is_text,
        &is_skip,
        !TEXT_LAYER_PAGE.with(|k| k.get()),
    )
    .into_iter()
    .enumerate()
    {
        for c in children {
            let t = region_texts[c].trim();
            if !t.is_empty() {
                merge_suffix[head].push(' ');
                merge_suffix[head].push_str(t);
            }
            consumed[c] = true;
        }
    }

    // Whether each node comes from a region inside a form or key-value area,
    // for `continue_lists_past_asides`: filled up to the nodes so far at the
    // top of every iteration, with the previous region's flag.
    let in_container: Vec<bool> = regions
        .iter()
        .map(|r| {
            let ra = area(r.l, r.t, r.r, r.b).max(1.0);
            !matches!(r.label, "form" | "key_value_region")
                && regions.iter().any(|c| {
                    matches!(c.label, "form" | "key_value_region")
                        && inter(r, c.l, c.t, c.r, c.b) / ra > 0.8
                })
        })
        .collect();
    let mut node_in_container: Vec<bool> = Vec::new();
    let mut last_in_container = false;
    // The container each region is a child of (#1233): the smallest it sits
    // > 0.8 inside, as `order_with_containers` assigns it — which placed
    // every container right before its children.
    let parent_container: Vec<Option<usize>> = regions
        .iter()
        .map(|r| {
            // Page furniture is no container's child: docling assembles
            // headers and footers apart from the body (`page.assembled.headers`).
            if is_container_label(r.label) || matches!(r.label, "page_header" | "page_footer") {
                return None;
            }
            let ra = area(r.l, r.t, r.r, r.b).max(1.0);
            regions
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    is_container_label(c.label) && inter(r, c.l, c.t, c.r, c.b) / ra > 0.8
                })
                .min_by(|(_, a), (_, b)| {
                    let key = |c: &Region| (area(c.l, c.t, c.r, c.b), -c.score);
                    key(a)
                        .partial_cmp(&key(b))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(k, _)| k)
        })
        .collect();
    // The container group open on the page: its region and the node its
    // children start at.
    let mut open_group: Option<(usize, usize)> = None;
    for (i, region) in regions.iter().enumerate() {
        // A region outside the open container ends its group.
        if let Some((c, start)) = open_group {
            if parent_container[i] != Some(c) {
                close_container_group(&mut nodes, &regions[c], start);
                open_group = None;
            }
        }
        node_in_container.resize(nodes.len(), last_in_container);
        last_in_container = in_container[i];
        if consumed[i] {
            continue;
        }
        // docling's `form` / `key_value_region` container (#1233): a
        // `form_area` / `key_value_area` group holding its children, which
        // follow it in the reading order.
        if is_container_label(region.label) {
            open_group = Some((i, nodes.len()));
            continue;
        }
        // Page headers/footers: docling emits them as furniture blocks
        // (`<page_header>`/`<page_footer>` with a layer + location + text) at
        // their reading-order position, not as body — emit them, don't skip.
        if matches!(region.label, "page_header" | "page_footer") {
            let text = region_texts[i].clone();
            if !text.is_empty() {
                nodes.push(Node::PageFurniture {
                    footer: region.label == "page_footer",
                    location: norm_loc(region, page.width, page_h),
                    text: md_escape(&text),
                });
            }
            continue;
        }
        if is_skipped(region.label) {
            continue;
        }
        // Layout provenance for this region, normalized to docling's 0–511 grid.
        let loc = norm_loc(region, page.width, page_h);
        if region.label == "picture" {
            // The figure pixels are cropped from the page render for image export.
            // Captions are prose: markdown-escaped like a paragraph (the JSON
            // export unescapes back to the raw text, matching docling).
            let caption = caption_for[i]
                .map(|ci| md_escape(&region_texts[ci]))
                .filter(|t| !t.is_empty());
            // The caption's own region box (#609): docling gives every caption
            // the cluster it came from as its `prov`, not the picture's.
            let caption_location = caption_for[i]
                .filter(|_| caption.is_some())
                .map(|ci| norm_loc(&regions[ci], page.width, page_h));
            let classification = match &enrichments[i] {
                Some(Enrichment::PictureClasses(classes)) => Some(classes.clone()),
                _ => None,
            };
            // Without the page render (text-layer-only build) a picture keeps
            // its caption/classification but carries no cropped pixels.
            #[cfg(feature = "ocr-prep")]
            let image =
                crate::timing::timed("crop_region", || crop_region(page, region, picture_scale));
            #[cfg(not(feature = "ocr-prep"))]
            let image: Option<PictureImage> = None;
            nodes.push(located(
                loc,
                Node::Picture {
                    caption,
                    caption_href: None,
                    image,
                    classification,
                    description: None,
                    // docling's layout pipeline parents a figure's caption to
                    // the picture itself (#390) — the one backend that does.
                    caption_parent: CaptionParent::Item,
                    caption_location,
                },
            ));
            let children: Vec<Node> = picture_children[i]
                .iter()
                .zip(&child_texts[i])
                .filter_map(|(r, text)| {
                    picture_child_node(r, text, norm_loc(r, page.width, page_h))
                })
                .collect();
            if !children.is_empty() {
                nodes.push(Node::PictureChildren(children));
            }
            continue;
        }
        let mut text = region_texts[i].clone();
        text.push_str(&merge_suffix[i]);
        // A region that claimed no text is nothing to emit — except a table:
        // docling keeps every table cluster as a `TableItem`, cells or not
        // (a wrapper cluster is exempt from `keep_empty_clusters`), and a
        // table without text is the common case of one pasted as an image
        // on a page converted without OCR (#1114). Skipped here, it took
        // the caption [`pair_graphic_captions`] had already handed it along:
        // the caption's own slot is consumed, so its text — real text-layer
        // text — vanished from every export.
        if text.is_empty() && !is_table_like(region.label) {
            continue;
        }
        match region.label {
            // docling assembles checkboxes as TEXT_ELEM items (the region's
            // cells are the option label, e.g. right_to_left_03's بلی/خير)
            // and its Markdown serializer renders them as task-list lines
            // (`- [x] …`) — mirrored by [`Node::CheckboxItem`].
            // Located like every other text item, so the JSON item carries
            // its page and box (#609) — a chunk of checkboxes has a page.
            // The label without a leading ballot-box glyph: the item's state
            // already says what `☐` / `☒` drew (#609).
            "checkbox_selected" | "checkbox_unselected" => nodes.push(located(
                loc,
                Node::CheckboxItem {
                    checked: region.label == "checkbox_selected",
                    text: md_escape(strip_checkbox_glyph(&text)),
                },
            )),
            // docling renders both the document title and section headers as
            // `##` (it never emits a top-level `#` for PDFs), so match that.
            // A heading a link annotation covers carries it (#1397 — docling's
            // `_match_hyperlink` runs on section headers and titles too): a
            // level-2 `section_header` [`Node::LabeledText`], `## [text](uri)`
            // in the Markdown, the raw text and `hyperlink` in the JSON.
            "title" | "section_header" => {
                let hyperlink = region_hyperlink(region, &page.links);
                if let Some(uri) = &hyperlink {
                    drop_covered_anchors(&mut links, uri, &region_texts[i]);
                }
                let text = md_escape(&text);
                nodes.push(located(
                    loc,
                    match hyperlink {
                        Some(uri) => Node::LabeledText {
                            label: "section_header".into(),
                            text,
                            href: Some(uri),
                            level: Some(2),
                        },
                        None => Node::Heading { level: 2, text },
                    },
                ))
            }
            // docling's `ListItemMarkerProcessor.process_list_item` runs on
            // every PDF list item: a leading bullet glyph or enumeration marker
            // followed by whitespace is split off into the item's `marker`, and
            // docling-core's Markdown then prints `- text` for a bullet, `N. text`
            // for an `N.` marker and `- a) text` for any other marker holding a
            // letter or digit (see [`list_item_node`]). The symbol-font bullets
            // docling-parse filters out of its cells are stripped first.
            // A list item covered by a link annotation carries it (#1388,
            // docling's `_match_hyperlink` runs on every text element).
            "list_item" => {
                let hyperlink = region_hyperlink(region, &page.links);
                if let Some(uri) = &hyperlink {
                    drop_covered_anchors(&mut links, uri, &region_texts[i]);
                }
                nodes.push(with_list_hyperlink(
                    list_item_node(&text, loc, false),
                    hyperlink,
                ));
            }
            // TableFormer structure (cells + spans, text matched from word cells)
            // when available; otherwise geometric grid reconstruction; finally a
            // single cell.
            "table" | "document_index" => {
                // TableFormer grids carry first-class cells (#240: text +
                // page-point bbox + span rectangle + OTSL header roles) into
                // the public model, and the DocLang structure overlay derives
                // from them so DCLX emits real span/header tokens. The
                // geometric fallback has no per-cell records.
                // A table no word landed in is docling's empty table: with
                // nothing to match, TableFormer's structure yields no cell
                // (`tf_predictor.predict` builds its responses from the
                // word→cell matches, so `num_rows` = `num_cols` = 0) — not
                // the predicted grid of blank cells, which would print as a
                // block of empty pipes. It keeps its place, its box and its
                // caption.
                let blank = text.is_empty()
                    && table_rows[i]
                        .as_ref()
                        .is_none_or(|g| g.rows.iter().flatten().all(|c| c.trim().is_empty()));
                let (mut rows, cells, structure) =
                    match table_rows[i].clone().filter(|_| !blank).map(normalize_grid) {
                        _ if blank => (Vec::new(), None, None),
                        Some(grid) => {
                            let nrows = grid.rows.len();
                            let ncols = grid.rows.first().map_or(0, Vec::len);
                            let structure = structure_from_cells(&grid.cells, nrows, ncols);
                            (grid.rows, Some(grid.cells), Some(structure))
                        }
                        None => {
                            let rows = reconstruct_table(region, &page.cells);
                            let rows = if rows.iter().any(|r| r.len() > 1) {
                                rows
                            } else {
                                vec![vec![text.clone()]]
                            };
                            (rows, None, None)
                        }
                    };
                // The paired caption (#265) rides on the table — docling's
                // TableItem.captions ref; Markdown prints it above the grid,
                // the JSON export emits the $ref, DocLang the <caption>.
                let caption = table_caption_for[i]
                    .map(|ci| md_escape(&region_texts[ci]))
                    .filter(|t| !t.is_empty());
                // Its own region box becomes the caption item's `prov` (#609).
                let caption_location = table_caption_for[i]
                    .filter(|_| caption.is_some())
                    .map(|ci| norm_loc(&regions[ci], page.width, page_h));
                // Rich cells (docling#3906): the covering cell's blocks are its
                // text followed by the nested picture(s). docling's Markdown
                // renders a `RichTableCell` through the serializer — the
                // group's children joined by blank lines, newlines flattened
                // to spaces — so the flat `rows` text becomes
                // `text  <!-- image -->`; the first-class `cells` (the JSON
                // `table_cells` / `grid`) keep the plain text, as upstream.
                let mut cell_blocks: Option<Vec<Vec<Vec<Node>>>> = None;
                if let (Some(by_cell), Some(fc)) = (rich_cell_pictures.get(&i), cells.as_ref()) {
                    let nrows = rows.len();
                    let ncols = rows.iter().map(Vec::len).max().unwrap_or(0);
                    let mut blocks = vec![vec![Vec::<Node>::new(); ncols]; nrows];
                    for (cell_idx, pics) in by_cell {
                        let cell = &fc[*cell_idx];
                        let (r, c) = (cell.start_row, cell.start_col);
                        if r >= nrows || c >= ncols {
                            continue;
                        }
                        let mut parts: Vec<String> = Vec::new();
                        let mut cell_nodes: Vec<Node> = Vec::new();
                        if !cell.text.trim().is_empty() {
                            parts.push(cell.text.clone());
                            cell_nodes.push(Node::Paragraph {
                                text: cell.text.clone(),
                            });
                        }
                        for &p in pics {
                            parts.push("<!-- image -->".to_string());
                            let classification = match &enrichments[p] {
                                Some(Enrichment::PictureClasses(classes)) => Some(classes.clone()),
                                _ => None,
                            };
                            #[cfg(feature = "ocr-prep")]
                            let image = crop_region(page, &regions[p], picture_scale);
                            #[cfg(not(feature = "ocr-prep"))]
                            let image: Option<PictureImage> = None;
                            cell_nodes.push(located(
                                norm_loc(&regions[p], page.width, page_h),
                                Node::Picture {
                                    caption: None,
                                    caption_href: None,
                                    image,
                                    classification,
                                    description: None,
                                    caption_parent: Default::default(),
                                    caption_location: None,
                                },
                            ));
                        }
                        let rendered = parts.join("  ");
                        for row in rows.iter_mut().skip(r).take(cell.row_span) {
                            for slot in row.iter_mut().skip(c).take(cell.col_span) {
                                *slot = rendered.clone();
                            }
                        }
                        blocks[r][c] = cell_nodes;
                    }
                    cell_blocks = Some(blocks);
                }
                nodes.push(located(
                    loc,
                    Node::Table(Table {
                        exact_cell_boxes: None,
                        cell_anchors: Vec::new(),
                        footnotes: Vec::new(),
                        footnotes_as_runs: false,
                        rows,
                        location: None,
                        structure,
                        cell_blocks,
                        cells,
                        caption,
                        // As for pictures: the caption is the table's child.
                        caption_parent: CaptionParent::Item,
                        caption_location,
                        // docling keeps a TOC region's label on the
                        // `TableItem` (#1091); the Markdown is a table either way.
                        document_index: region.label == "document_index",
                    }),
                ));
            }
            // A formula region is docling's `formula` item either way: `orig`
            // the raw glyph text, `prov` the region, and `text` the LaTeX the
            // CodeFormula model decodes it to under formula enrichment —
            // empty without it (#1120). The `<!-- formula-not-decoded -->`
            // placeholder is the Markdown serializer's spelling of that
            // empty text, not the item: emitted here as a bare paragraph it
            // reached the JSON as a `text` item with no page, no box and no
            // raw text, which a citation or a chunk could not place.
            "formula" => {
                let latex = match &enrichments[i] {
                    Some(Enrichment::Formula { latex }) => latex.clone(),
                    _ => String::new(),
                };
                nodes.push(Node::Formula {
                    latex,
                    orig: text.clone(),
                    location: Some(loc),
                });
            }
            // Code blocks: use the space-glyph-only grouping (monospace keeps its
            // source spacing) and emit a fenced block, preserving the line breaks
            // and indentation of the source (unlike prose, which reflows). pdfium
            // still inserts spaces around tight punctuation (`console .log`,
            // `add (3 , 5)`); tighten them to match docling-parse's source spacing.
            "code" => {
                // `code_region_text` preserves line breaks/indentation and tightens
                // each line itself; the fallback prose `text` is tightened here.
                let code = code_region_text(region, &page.code_cells);
                let code = if code.is_empty() {
                    tighten_code_punct(&text)
                } else {
                    code
                };
                // With code enrichment the CodeFormula model rewrites the block
                // (and names its language); `orig` keeps the raw extraction in
                // docling's shape — its parser has no line-preserving code
                // path, so its `orig` is the same code with the lines joined
                // by single spaces (indentation collapsed).
                // docling's parser has no line-preserving code path — its code
                // items carry the lines joined by single spaces. That flat
                // form is what every byte-conformance surface serializes
                // (legacy Markdown, JSON, DocLang); the line-preserving
                // extraction rides in `pretty` for strict Markdown only.
                let flat = code
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                let node = match &enrichments[i] {
                    Some(Enrichment::Code {
                        language,
                        text: enriched,
                    }) => Node::Code {
                        language: language.clone(),
                        text: enriched.clone(),
                        orig: Some(flat),
                        pretty: None,
                    },
                    _ => Node::Code {
                        language: None,
                        text: flat,
                        orig: None,
                        pretty: Some(code),
                    },
                };
                nodes.push(located(loc, node));
                // docling emits the `Listing N:` caption after the code block.
                if let Some(ci) = code_caption_for[i] {
                    let cap = md_escape(&region_texts[ci]);
                    if !cap.is_empty() {
                        // With its own region box, like every caption (#609).
                        nodes.push(located(
                            norm_loc(&regions[ci], page.width, page_h),
                            Node::Paragraph { text: cap },
                        ));
                    }
                }
            }
            // A caption no graphic claimed (a paired one is consumed with its
            // picture/table/code above): docling keeps it in the body as a
            // `caption` item (#1091), not `text` — the Markdown is the same
            // line either way.
            "caption" => {
                let hyperlink = region_hyperlink(region, &page.links);
                if let Some(uri) = &hyperlink {
                    drop_covered_anchors(&mut links, uri, &region_texts[i]);
                }
                nodes.push(located(
                    loc,
                    Node::Caption {
                        text: md_escape(&text),
                        href: hyperlink,
                    },
                ))
            }
            // text, footnote → paragraph
            _ => {
                // docling parity (`PageAssembleModel._match_hyperlink`): when
                // link annotations cover ≥ half of the region's box, the
                // hyperlink attaches to the item and the legacy Markdown
                // serializer wraps its full text — 2206.01062's footnote URLs
                // render as `[1 https://…](https://…)`. Sparse in-paragraph
                // citation links stay below the 0.5 coverage threshold and
                // remain plain text, exactly like docling.
                //
                // Every text region, as upstream's page_assemble matches every
                // TEXT_ELEM label (#1388). This used to be footnotes only, after
                // an older groundtruth generation that linked nothing else;
                // upstream's current files link plain text and list items too
                // (`elsevier-00`'s references, `acroform_sample`), and a
                // linked paragraph or list item used to lose its URL — the
                // reporter's FDA slides kept none of their seven.
                let escaped = md_escape(&text);
                let hyperlink = region_hyperlink(region, &page.links);
                if let Some(uri) = &hyperlink {
                    drop_covered_anchors(&mut links, uri, &region_texts[i]);
                }
                // A linked item keeps docling's label and carries its link as
                // the item's `hyperlink` (the JSON's `text` stays the raw
                // text, not Markdown); every other serializer renders it as
                // the `[text](uri)` paragraph docling's Markdown writes.
                let node = if region.label == "footnote" || hyperlink.is_some() {
                    Node::LabeledText {
                        // docling's own label; anything else reaching this
                        // arm is a paragraph, written as a `text` item.
                        label: if region.label == "footnote" {
                            "footnote"
                        } else {
                            "text"
                        }
                        .into(),
                        text: escaped,
                        href: hyperlink,
                        level: None,
                    }
                } else {
                    // The wrap hyphen rides on the open paragraph (#919).
                    let mut escaped = escaped;
                    if wraps[i] {
                        escaped.push('\u{ad}');
                    }
                    Node::Paragraph { text: escaped }
                };
                nodes.push(located(loc, node))
            }
        }
    }
    if let Some((c, start)) = open_group {
        close_container_group(&mut nodes, &regions[c], start);
    }
    node_in_container.resize(nodes.len(), last_in_container);
    continue_lists_past_asides(&mut nodes, &node_in_container);
    // A `/Rotate`-normalized scanned page (see `pdfium_backend`) was assembled
    // in upright space; rotate the finished geometry back so locations and the
    // page size are display-space, like docling and every viewer report them.
    if page.rotation != 0 {
        rotate_nodes_to_display(&mut nodes, page.rotation);
    }
    (nodes, links)
}

/// What a page node does to the list docling is filling while it builds the
/// document (`current_list` in `ReadingOrderModel`).
enum ListRole {
    /// A list item: it opens a list or joins the open one.
    Item,
    /// A picture (its children with it), chart, table or code block: docling
    /// adds it to the parent and leaves the list open.
    Aside,
    /// Anything else — a paragraph, heading, formula, caption, footnote, page
    /// header or footer: docling's text elements, each of which closes the
    /// list.
    Closes,
}

fn list_role(n: &Node) -> ListRole {
    let n = match n {
        Node::Located { inner, .. } => inner.as_ref(),
        other => other,
    };
    match n {
        Node::ListItem { .. } => ListRole::Item,
        Node::Picture { .. }
        | Node::PictureChildren(_)
        | Node::Chart { .. }
        | Node::Table(_)
        | Node::Code { .. } => ListRole::Aside,
        _ => ListRole::Closes,
    }
}

/// docling's list continuation (`_readingorder_elements_to_docling_doc`):
/// only a text element that is not a list item closes the open list, so a
/// picture, table or code block met between two list items goes into the
/// parent *after* the list group, and the items after it stay in the same
/// list — an icon beside a procedure reads after the whole procedure, not
/// between two of its steps. Lists here are runs of [`Node::ListItem`] the
/// exports group, so such a node moves past the list items that follow it.
/// In a form or key-value area (`in_container`, per node) docling splits
/// lists on any other element instead, so there it closes the list. Per
/// page: a list that runs on from the previous page with no page header or
/// footer between does not hold back the page's first pictures, as docling's
/// would. A form area inside a list does not close it upstream, but its
/// flattened children do here; a graphic's footnote, a node of its own here,
/// closes it too (upstream it hangs on the graphic).
fn continue_lists_past_asides(nodes: &mut Vec<Node>, in_container: &[bool]) {
    let mut out = Vec::with_capacity(nodes.len());
    let mut held = Vec::new();
    let mut open = false;
    for (n, &contained) in std::mem::take(nodes).into_iter().zip(in_container) {
        match list_role(&n) {
            ListRole::Item => {
                open = true;
                out.push(n);
            }
            ListRole::Aside if open && !contained => held.push(n),
            ListRole::Aside if !contained => out.push(n),
            ListRole::Aside | ListRole::Closes => {
                open = false;
                out.append(&mut held);
                out.push(n);
            }
        }
    }
    out.append(&mut held);
    *nodes = out;
}

/// One child of a picture as docling's `ReadingOrderModel._add_child_elements`
/// writes it under the `PictureItem`: a heading for a `section_header` /
/// `title` (upstream remaps title to section header), a list item for a
/// `list_item`, a furniture-layer text for a page header/footer, a caption,
/// otherwise a text item. `None` for a child that claimed no text.
fn picture_child_node(region: &Region, text: &str, loc: [u16; 4]) -> Option<Node> {
    if text.is_empty() {
        return None;
    }
    Some(match region.label {
        "title" | "section_header" => located(
            loc,
            Node::Heading {
                level: 2,
                text: md_escape(text),
            },
        ),
        // docling-core's `add_list_item` under a non-list parent opens a
        // list group per item, so every child item starts its own list;
        // `_add_child_elements` runs the marker processor on it too.
        "list_item" => list_item_node(text, loc, true),
        "page_header" | "page_footer" => Node::PageFurniture {
            footer: region.label == "page_footer",
            location: loc,
            text: md_escape(text),
        },
        "caption" => located(
            loc,
            Node::Caption {
                text: md_escape(text),
                href: None,
            },
        ),
        _ => located(
            loc,
            Node::Paragraph {
                text: md_escape(text),
            },
        ),
    })
}

/// Rotate one 0–511 location bbox 90° clockwise on the grid (top-left origin):
/// `(x, y) → (511 - y, x)`.
fn rot_loc_cw(l: [u16; 4]) -> [u16; 4] {
    [511 - l[3], l[0], 511 - l[1], l[2]]
}

/// Map upright-space geometry back to display space for a page whose `/Rotate`
/// was normalized away before inference: every `<location>` rotates `rot`°
/// clockwise on the 0–511 grid (the grid is per-axis normalized, so no page
/// dims are needed), and the `PageInfo` size returns to the display box. Node
/// text and order are untouched — reading order was decided upright, which is
/// the whole point.
fn rotate_nodes_to_display(nodes: &mut [Node], rot: u16) {
    let quarter_turns = (rot / 90) as usize;
    let rot_loc = |l: &mut [u16; 4]| {
        for _ in 0..quarter_turns {
            *l = rot_loc_cw(*l);
        }
    };
    fn walk(node: &mut Node, rot_loc: &impl Fn(&mut [u16; 4]), swap_dims: bool) {
        match node {
            Node::PageInfo { width, height, .. } => {
                if swap_dims {
                    std::mem::swap(width, height);
                }
            }
            Node::Located { location, inner } => {
                rot_loc(location);
                walk(inner, rot_loc, swap_dims);
            }
            Node::Furniture { inner, .. } => walk(inner, rot_loc, swap_dims),
            Node::Group { children, .. } | Node::PictureChildren(children) => {
                for c in children {
                    walk(c, rot_loc, swap_dims);
                }
            }
            Node::ListItem { location, .. }
            | Node::Formula { location, .. }
            | Node::Chart { location, .. } => {
                if let Some(l) = location {
                    rot_loc(l);
                }
            }
            Node::PageFurniture { location, .. } => rot_loc(location),
            Node::Table(t) => {
                if let Some(l) = &mut t.location {
                    rot_loc(l);
                }
            }
            _ => {}
        }
    }
    let swap_dims = quarter_turns % 2 == 1;
    for node in nodes {
        walk(node, &rot_loc, swap_dims);
    }
}

/// Merge paragraph fragments split across a column or page break. docling joins a
/// paragraph whose previous fragment ends mid-sentence (a letter, not sentence
/// punctuation) with a lowercase continuation: `…definition of` + `lists in…` →
/// `…definition of lists in…`. The fragments are consecutive paragraphs, or
/// separated only by figure(s) the text wraps around: a column whose body flows
/// past a figure resumes below it (`…The wing type that is` ⟶[figure]⟶ `the most
/// common…`), and docling emits the whole paragraph before the figure. A heading,
/// table, or list between them ends the paragraph (no merge).
/// A paragraph that is really a figure/table caption (`Fig. 1. …`, `Table 2 …`).
/// Used to skip an unpaired caption when stitching a paragraph that wraps around
/// a figure.
fn looks_like_caption(text: &str) -> bool {
    let head: String = text.trim_start().chars().take(14).collect();
    (head.starts_with("Fig") || head.starts_with("Table"))
        && head.contains(|c: char| c.is_ascii_digit())
}

/// A paragraph fragment is "open" — i.e. it might continue into the next
/// paragraph — when it ends mid-word (a letter) or with a wrap hyphen/dash.
/// docling joins `vocab-` + `ulary` → `vocab- ulary`.
fn paragraph_is_open(text: &str) -> bool {
    // docling's merge head test (`.+([a-z,\-\u00AD])\s*`): at least two chars,
    // ending in an ASCII lowercase letter, a comma, a hyphen, or a soft
    // hyphen. The comma matters: 2206's "…In phase four," resumes across the
    // page break. Uppercase/non-Latin endings do not merge, exactly as
    // upstream (the dash family is already `-` here — clean_text normalized).
    let t = text.trim_end();
    t.chars().count() >= 2
        && t.chars()
            .next_back()
            .is_some_and(|c| matches!(c, 'a'..='z' | ',' | '-' | '\u{ad}'))
}

/// The paragraph text inside a node, looking through a [`Node::Located`]
/// provenance wrapper (PDF body paragraphs are wrapped since they carry a
/// `<location>`). Returns `None` for non-paragraph nodes.
fn as_paragraph(n: &Node) -> Option<&str> {
    match n {
        Node::Paragraph { text } => Some(text),
        Node::Located { inner, .. } => match inner.as_ref() {
            Node::Paragraph { text } => Some(text),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a node is a picture, looking through a [`Node::Located`] wrapper.
fn is_picture_node(n: &Node) -> bool {
    match n {
        Node::Picture { .. } => true,
        Node::Located { inner, .. } => matches!(inner.as_ref(), Node::Picture { .. }),
        _ => false,
    }
}

/// A node a forward paragraph merge looks straight past: a figure or *table*
/// the text wraps around, or a page header/footer that falls between the two
/// fragments of a paragraph continuing across a page break (docling's merge
/// skip-labels: page_header, page_footer, table, picture, caption, footnote —
/// 2206's "…In phase four," resumes after a full caption+table+figure block).
fn is_merge_trailer(n: &Node) -> bool {
    is_picture_node(n)
        || matches!(
            n,
            Node::PageFurniture { .. }
                | Node::PageInfo { .. }
                | Node::ProvContinuation { .. }
                | Node::Table(_)
                | Node::PictureChildren(_)
        )
        || matches!(n, Node::Located { inner, .. } if matches!(inner.as_ref(), Node::Table(_)))
        || is_footnote_node(n)
        || as_paragraph(n).is_some_and(looks_like_caption)
}

/// Whether a node is a footnote item (a [`Node::LabeledText`] labelled
/// `footnote`), looking through a [`Node::Located`] wrapper — one of
/// docling's merge skip-labels: a footnote between the two halves of a
/// paragraph is looked past, never merged into.
fn is_footnote_node(n: &Node) -> bool {
    let n = match n {
        Node::Located { inner, .. } => inner.as_ref(),
        other => other,
    };
    matches!(n, Node::LabeledText { label, .. } if label == "footnote")
}

/// Rebuild node `i` as a paragraph with `text`, preserving its `<location>`
/// wrapper (and thus provenance) if it had one.
fn reparagraph(node: &Node, text: String) -> Node {
    match node {
        Node::Located { location, .. } => located(*location, Node::Paragraph { text }),
        _ => Node::Paragraph { text },
    }
}

/// Whether `text` opens with a coordinating conjunction as a whole word
/// (German, English, French, Dutch, Spanish): after a line-final `-` it means
/// an elliptical compound, never the second half of a wrapped word.
fn starts_with_conjunction(text: &str) -> bool {
    let word: String = text
        .chars()
        .take_while(|c| c.is_alphabetic())
        .collect::<String>()
        .to_lowercase();
    matches!(
        word.as_str(),
        "und" | "oder" | "bzw" | "sowie" | "and" | "or" | "et" | "ou" | "en" | "y"
    )
}

/// Drop the soft hyphen an unmerged paragraph still ends with (see
/// [`clean_text_keep_wrap`]): a word split nothing continued is just a word.
fn strip_wrap_marks(nodes: &mut [Node]) {
    for n in nodes {
        let n = match n {
            Node::Located { inner, .. } => inner.as_mut(),
            other => other,
        };
        if let Node::Paragraph { text } = n {
            if text.ends_with('\u{ad}') {
                text.pop();
            }
        }
    }
}

/// Which fragments [`merge_continuations`] joins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Continuations {
    /// Pages the layout model laid out: docling's `predict_merges`, whose
    /// same-page half (into the next column) ran per page, so only across a
    /// page break. Two paragraphs down one column stay two: the layout model
    /// saw two.
    AcrossPages,
    /// The text-layer paths, where each line is a region of its own: the
    /// merge is what builds their paragraphs, down a column as across pages.
    Lines,
}

/// docling#4387 (`ReadingOrderModel`, `_TOKEN_BEFORE_HYPHEN_RE`): a hard
/// hyphen ending a paragraph fragment belongs to the word when the token
/// before it is one character (`n-` / `octanal`) or the continuation opens on
/// a digit (`6-methyl-` / `5-hepten-2-one`), or the token ends in an
/// uppercase letter and the continuation opens lowercase (docling#5498,
/// `DNA-` / `binding`) — no hyphenation rule places any of them. The
/// fragments then join without a space and the hyphen stays.
/// A hyphen after a space (`cost is -`) is no such token.
fn hyphen_belongs_to_word(a: &str, b: &str) -> bool {
    let Some(stem) = a.strip_suffix('-') else {
        return false;
    };
    let token: String = stem
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    // `token` is reversed: its first char is the one before the hyphen.
    let next = b.trim_start().chars().next();
    !token.is_empty()
        && (token.chars().count() == 1
            || next.is_some_and(|c| c.is_ascii_digit())
            || (token.chars().next().is_some_and(char::is_uppercase)
                && next.is_some_and(char::is_lowercase)))
}

pub(crate) fn merge_continuations(nodes: &mut Vec<Node>, how: Continuations) {
    merge_open_paragraphs(nodes, how);
    strip_wrap_marks(nodes);
}

/// [`merge_continuations`] without the final wrap-mark strip: the streaming
/// buffer still holds open paragraphs a later page may continue.
fn merge_open_paragraphs(nodes: &mut Vec<Node>, how: Continuations) {
    let mut i = 0;
    while i + 1 < nodes.len() {
        let Some(a) = as_paragraph(&nodes[i]) else {
            i += 1;
            continue;
        };
        // A figure/table caption is a self-contained unit; body text resuming
        // after a figure is the continuation case, not the caption itself. Never
        // stitch *from* a caption — otherwise a caption that ends in a lone glyph
        // (`Fig. 5. … PubTabNet. μ`) would swallow a following stray figure label
        // (a standalone `μ`) into `… μ μ`.
        if looks_like_caption(a) {
            i += 1;
            continue;
        }
        if !paragraph_is_open(a) {
            i += 1;
            continue;
        }
        // The continuation is the next paragraph, looking past any figures the
        // text wraps around — and a figure/table caption that was emitted as its
        // own paragraph (an above-the-figure caption that didn't pair), since the
        // body text resumes after the whole figure+caption block.
        let mut j = i + 1;
        let mut new_page = false;
        while nodes.get(j).is_some_and(is_merge_trailer) {
            new_page |= matches!(nodes[j], Node::PageInfo { .. });
            j += 1;
        }
        // A laid-out page's merges into the next column were made per page
        // (`predict_merges`); what is left is the page break. It is the
        // head's page that counts, as in upstream's `elem.page_no` test, so a
        // chain that crossed one goes on down the new page.
        if how == Continuations::AcrossPages && !new_page {
            i += 1;
            continue;
        }
        // docling's continuation regex allows either case, but its merge runs
        // over the pre-assembly element stream; at node level an uppercase
        // start is overwhelmingly a new sentence/heading fragment (allowing it
        // swallowed 2305's formula blocks and redp's chapter openers), so the
        // continuation stays lowercase-start here.
        let cont = nodes.get(j).and_then(as_paragraph).is_some_and(|b| {
            b.trim_start()
                .chars()
                .next()
                .is_some_and(char::is_lowercase)
        });
        if cont {
            let a = as_paragraph(&nodes[i]).unwrap().trim_end().to_string();
            let b = as_paragraph(&nodes[j]).unwrap().trim_start().to_string();
            // A soft hyphen -- or a hard hyphen followed by a lowercase
            // continuation (guaranteed lowercase by the `cont` gate above) --
            // is a word split across the break: strip it and join without a
            // space, docling#3888 ("vocab-" + "ulary" -> "vocabulary");
            // docling's older serializer kept the artifact ("vocab- ulary").
            // Everything else joins with the space, as before.
            // Exception (#920): a hard hyphen before a coordinating conjunction
            // is the elliptical compound (`Warte- und Behaltefristen`), not a
            // wrapped word -- no word is split as `Warte` + `und`. Kept with
            // its space; docling fuses these (`Warteund`), a deliberate
            // divergence (docs/MIGRATION.md).
            let elliptical = !a.ends_with('\u{ad}') && starts_with_conjunction(&b);
            // A hyphen that belongs to the word (docling#4387: after a
            // one-character token, or before a digit) stays, and the
            // fragments still join without a space.
            let merged = match a.strip_suffix('\u{ad}') {
                Some(stem) => format!("{stem}{b}"),
                None if elliptical => format!("{a} {b}"),
                None if hyphen_belongs_to_word(&a, &b) => format!("{a}{b}"),
                None => match a.strip_suffix('-') {
                    Some(stem) => format!("{stem}{b}"),
                    None => format!("{a} {b}"),
                },
            };
            // Keep node i's provenance wrapper; docling's merged paragraph keeps
            // the first fragment's geometry as its primary location — and, from
            // a page break on, one more `prov` per further fragment (#1127): a
            // located continuation leaves a marker right after the paragraph
            // (behind any from earlier joins) with its box, its page counted in
            // page markers, and the `charspan`s of the join.
            let marker = match &nodes[j] {
                Node::Located { location, .. }
                    if new_page && matches!(nodes[i], Node::Located { .. }) =>
                {
                    // `merged` is the head's text, the join (a space, or
                    // nothing after a split word), then `b`.
                    let head = merged.strip_suffix(b.as_str()).unwrap_or(&merged);
                    let page_skip = nodes[i + 1..j]
                        .iter()
                        .filter(|n| matches!(n, Node::PageInfo { .. }))
                        .count();
                    Some(Node::ProvContinuation {
                        location: *location,
                        prev_end: docling_core::text_char_len(head.trim_end()),
                        span: [
                            docling_core::text_char_len(head),
                            docling_core::text_char_len(&merged),
                        ],
                        page_skip,
                        exact: None,
                    })
                }
                _ => None,
            };
            nodes[i] = reparagraph(&nodes[i], merged);
            nodes.remove(j);
            if let Some(marker) = marker {
                let at = i
                    + 1
                    + nodes[i + 1..]
                        .iter()
                        .take_while(|n| matches!(n, Node::ProvContinuation { .. }))
                        .count();
                // The fragment before ends where this join begins (a split
                // word's hyphen, counted in its span, is gone now).
                if let (
                    Node::ProvContinuation { prev_end, .. },
                    Some(Node::ProvContinuation { span, .. }),
                ) = (&marker, nodes.get_mut(at - 1))
                {
                    span[1] = *prev_end;
                }
                nodes.insert(at, marker);
            }
            // Re-check i: the merged paragraph may continue further.
        } else {
            i += 1;
        }
    }
}

/// How many leading nodes of `nodes` are safe to flush now — i.e. cannot be
/// rewritten by a future [`merge_continuations`] once more pages are appended.
///
/// A forward merge can only start from an "open" paragraph (ends mid-word) and
/// only reaches across trailing pictures and figure/table captions. So we scan
/// from the end past those skippable trailers: if the first non-skippable node is
/// an open paragraph, it (and the trailers after it) must be held; anything else —
/// a closed paragraph, a heading, a table, a list — blocks any forward merge, so
/// the whole buffer is safe to flush.
fn hold_start(nodes: &[Node]) -> usize {
    for k in (0..nodes.len()).rev() {
        // Skippable trailers (figures, page furniture, captions): a forward merge
        // looks straight past them.
        if is_merge_trailer(&nodes[k]) {
            continue;
        }
        match as_paragraph(&nodes[k]) {
            // An open body paragraph might still pull a continuation off the next
            // page — hold from here to the end.
            Some(text) if paragraph_is_open(text) => return k,
            // A closed paragraph, heading, table, list, etc. ends the paragraph:
            // nothing after it can merge backwards across it. Flush everything.
            _ => return nodes.len(),
        }
    }
    // Only skippable trailers (or empty) and no open paragraph to anchor a merge.
    nodes.len()
}

/// Streaming counterpart of [`merge_continuations`]: feed per-page node batches in
/// document order and get back the prefix that is final (its cross-page merges are
/// resolved and no future page can change it), holding back only the small tail
/// that might still merge into the next page. Concatenating every flushed batch
/// (then [`finish`](Self::finish)) yields exactly the same nodes as running
/// [`merge_continuations`] once over the whole document.
pub(crate) struct StreamAssembler {
    pending: Vec<Node>,
    how: Continuations,
}

impl StreamAssembler {
    pub(crate) fn new(how: Continuations) -> Self {
        Self {
            pending: Vec::new(),
            how,
        }
    }

    /// Append one page's nodes, resolve merges within the buffer, and return the
    /// now-final prefix to emit (possibly empty).
    pub(crate) fn push(&mut self, mut nodes: Vec<Node>) -> Vec<Node> {
        self.pending.append(&mut nodes);
        merge_open_paragraphs(&mut self.pending, self.how);
        let cut = hold_start(&self.pending);
        let tail = self.pending.split_off(cut);
        let mut done = std::mem::replace(&mut self.pending, tail);
        strip_wrap_marks(&mut done);
        done
    }

    /// Flush whatever is left after the last page (the held tail is final once no
    /// more pages can follow).
    pub(crate) fn finish(mut self) -> Vec<Node> {
        strip_wrap_marks(&mut self.pending);
        self.pending
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cells_text, clean_text, is_note_of, looks_like_note_call, merge_overlapping_regulars,
        reclaim_heading_body_footers,
    };

    /// #1408: a page un-rotated for inference holds its bitmap upright; the
    /// page image goes back to the display frame the page size and the
    /// `prov` boxes are in — the bitmap the page was rendered as.
    #[test]
    #[cfg(feature = "ocr-prep")]
    fn the_page_image_is_the_display_render_of_an_unrotated_page() {
        use crate::pdfium_backend::PdfPage;
        // A 6 × 4 px display render at 2 px/pt, every pixel distinct.
        let display =
            image::RgbImage::from_fn(6, 4, |x, y| image::Rgb([x as u8 * 40, y as u8 * 60, 7]));
        for deg in [0u16, 90, 180, 270] {
            let mut page =
                PdfPage::from_cells_with_image(3.0, 2.0, 2.0, Vec::new(), display.clone());
            page.unrotate(deg);
            if deg == 90 || deg == 270 {
                assert_eq!(
                    page.image.dimensions(),
                    (4, 6),
                    "{deg}: upright for inference"
                );
            }
            let out = super::page_image(&page, None).expect("a page image");
            assert_eq!((out.width, out.height), (6, 4), "{deg}");
            let decoded = image::load_from_memory(&out.data).unwrap().to_rgb8();
            assert_eq!(decoded, display, "{deg}");
        }
    }

    /// docling drops a picture covering > 90 % of the page (its labels then
    /// read out as text); a dominant-but-not-full figure and any other label
    /// stay whatever their size.
    #[test]
    fn full_page_pictures_are_dropped_like_docling() {
        use super::drop_full_page_pictures;
        use crate::layout::Region;
        let region = |label: &'static str, l, t, r, b| Region {
            label,
            score: 0.99,
            l,
            t,
            r,
            b,
        };
        let mut regions = vec![
            region("picture", 0.0, 0.5, 478.9, 241.8),
            region("picture", 10.0, 10.0, 400.0, 200.0),
            region("table", 0.0, 0.0, 480.0, 243.0),
            region("text", 5.0, 5.0, 100.0, 20.0),
        ];
        drop_full_page_pictures(&mut regions, 480.75, 243.75);
        let labels: Vec<_> = regions.iter().map(|r| (r.label, r.l)).collect();
        assert_eq!(
            labels,
            vec![("picture", 10.0), ("table", 0.0), ("text", 5.0)]
        );
    }
    use super::{
        code_region_text, float_running_head, merge_continuations, resolve_link_anchors,
        Continuations, StreamAssembler,
    };
    use crate::layout::Region;
    use crate::pdfium_backend::{LinkAnnot, PdfPage, TextCell};
    use docling_core::Node;

    /// The int8-layout guard's coverage metric: cells under detections count,
    /// cells outside don't, whitespace cells are ignored, and a cell-less page
    /// reads as fully covered (nothing to rescue).
    #[test]
    fn layout_cell_coverage_counts_claimed_text_cells() {
        let cell = |text: &str, l: f32, t: f32| TextCell {
            text: text.into(),
            l,
            t,
            r: l + 40.0,
            b: t + 10.0,
        };
        let region = Region {
            label: "text",
            score: 0.9,
            l: 0.0,
            t: 0.0,
            r: 100.0,
            b: 50.0,
        };
        let cells = vec![
            cell("inside", 10.0, 10.0),
            cell("also inside", 10.0, 30.0),
            cell("outside", 10.0, 200.0),
            cell("   ", 10.0, 210.0), // whitespace: not counted at all
        ];
        let cov = super::layout_cell_coverage(std::slice::from_ref(&region), &cells);
        assert!((cov - 2.0 / 3.0).abs() < 1e-6, "got {cov}");
        assert_eq!(super::layout_cell_coverage(&[], &[]), 1.0);
        assert_eq!(super::layout_cell_coverage(&[], &cells), 0.0);
    }

    /// #1371: a kept table region goes in as an empty table in front of its
    /// own words; one with no words inside, in front of what follows it.
    #[test]
    fn insert_region_tables_places_the_empty_table() {
        let page = PdfPage::from_cells(512.0, 512.0, 1.0, Vec::new());
        let para = |loc: [u16; 4], t: &str| {
            super::located(
                loc,
                Node::Paragraph {
                    text: t.to_string(),
                },
            )
        };
        let mut nodes = vec![
            Node::PageInfo {
                page_no: 0,
                width: 512.0,
                height: 512.0,
            },
            para([10, 10, 500, 40], "intro"),
            para([110, 110, 150, 120], "cell word"),
            para([10, 400, 500, 420], "after"),
        ];
        let region = |l: f32, t: f32, r: f32, b: f32, label: &'static str| Region {
            label,
            score: 0.9,
            l,
            t,
            r,
            b,
        };
        super::insert_region_tables(
            &mut nodes,
            &page,
            &[
                region(100.0, 100.0, 300.0, 200.0, "table"),
                region(100.0, 250.0, 300.0, 300.0, "document_index"),
            ],
        );
        let tables: Vec<(usize, bool, [u16; 4])> = nodes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| match n {
                Node::Located { location, inner } => match inner.as_ref() {
                    Node::Table(t) => {
                        assert!(t.rows.is_empty() && t.cells.is_none(), "no structure");
                        Some((i, t.document_index, *location))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            tables,
            [
                (2, false, [100, 100, 300, 200]),
                (4, true, [100, 250, 300, 300])
            ]
        );
        assert_eq!(nodes.len(), 6, "the words are all still there");
    }

    /// #1370: the cells a page's detections bury inside pictures — only
    /// pictures the model also proposed as a table, and never a cell a table
    /// nested in the picture still exports.
    #[test]
    fn picture_silenced_cells_counts_table_like_pictures_only() {
        let reg = |label: &'static str, score: f32, l: f32, t: f32, r: f32, b: f32| Region {
            label,
            score,
            l,
            t,
            r,
            b,
        };
        let cell = |text: &str, l: f32, t: f32| TextCell {
            text: text.into(),
            l,
            t,
            r: l + 30.0,
            b: t + 8.0,
        };
        // A spreadsheet block: labels on the left, values on the right.
        let cells = vec![
            cell("Site preparation", 55.0, 60.0),
            cell("240,891", 510.0, 60.0),
            cell("16,455", 510.0, 76.0),
            cell("12.5 %", 510.0, 92.0),
            cell("Excavation", 66.0, 76.0),
            cell("   ", 66.0, 92.0),
            cell("4,512,300", 510.0, 300.0), // body text, outside the block
        ];
        let picture = reg("picture", 0.6, 47.0, 54.0, 547.0, 144.0);
        // The model's runner-up: a table over the value column.
        let raw_table = reg("table", 0.42, 468.0, 55.0, 547.0, 134.0);
        let (page_w, page_h) = (595.0, 842.0);
        let thresholded = [picture.clone()];
        let raw = [picture.clone(), raw_table.clone()];
        assert_eq!(
            super::picture_silenced_cells(&thresholded, &raw, &cells, page_w, page_h),
            (5, 3, 4),
            "two labels and three values buried; four numeric cells on the page"
        );
        // No table proposal: a chart's numeric labels — not counted.
        assert_eq!(
            super::picture_silenced_cells(&thresholded, &thresholded, &cells, page_w, page_h),
            (0, 0, 4)
        );
        // A table that survived the threshold exports the value column.
        let both = [
            picture.clone(),
            reg("table", 0.55, 468.0, 55.0, 547.0, 134.0),
        ];
        assert_eq!(
            super::picture_silenced_cells(&both, &raw, &cells, page_w, page_h),
            (2, 0, 4)
        );
        // A full-page picture is dropped downstream anyway.
        let full = [reg("picture", 0.6, 0.0, 0.0, 595.0, 842.0)];
        let raw_full = [full[0].clone(), raw_table];
        assert_eq!(
            super::picture_silenced_cells(&full, &raw_full, &cells, page_w, page_h),
            (0, 0, 4)
        );
    }

    /// #165: a picture no longer claims cells at 0.2 intersection-over-self.
    /// A line straddling the figure border (≤80 % contained) becomes an orphan
    /// region and is emitted as page text — before the fix its cells were
    /// silently erased. A line fully inside the picture is the picture's child
    /// (docling's `_set_cluster_children`): it survives the containment drop,
    /// leaves the page's reading order, and is written only under the picture
    /// in the JSON — never in the Markdown, like docling's picture serializer.
    #[test]
    fn border_straddlers_are_page_text_picture_interior_is_a_picture_child() {
        let pic = Region {
            label: "picture",
            score: 0.9,
            l: 0.0,
            t: 0.0,
            r: 100.0,
            b: 100.0,
        };
        // ~35 % of this cell overlaps the picture (l=90..120 of 0..100): above
        // the old 0.2 claim (was swallowed), below full containment (survives).
        let straddler = TextCell {
            text: "axis label".into(),
            l: 90.0,
            t: 40.0,
            r: 120.0,
            b: 48.0,
        };
        let interior = TextCell {
            text: "in-figure callout".into(),
            l: 10.0,
            t: 10.0,
            r: 60.0,
            b: 18.0,
        };
        let cells = vec![straddler, interior];
        let mut regions = vec![pic];
        super::add_orphan_regions(&mut regions, &cells);
        super::drop_contained_regulars(&mut regions);
        assert_eq!(
            regions.iter().filter(|r| r.label == "text").count(),
            2,
            "both unclaimed lines become orphans, and a picture swallows neither"
        );
        let parents = super::picture_parents(&regions);
        let parent_of = |l: f32| {
            regions
                .iter()
                .zip(&parents)
                .find(|(r, _)| r.label == "text" && r.l == l)
                .and_then(|(_, p)| *p)
        };
        assert_eq!(
            parent_of(10.0),
            Some(0),
            "the callout is the picture's child"
        );
        assert_eq!(parent_of(90.0), None, "the straddler is a page element");

        let page = PdfPage::from_cells(200.0, 200.0, 2.0, cells);
        let n = regions.len();
        let (nodes, _) = super::assemble_page(&page, regions, &vec![None; n], &vec![None; n], None);
        let children: Vec<&Node> = nodes
            .iter()
            .filter_map(|n| match n {
                Node::PictureChildren(c) => Some(c),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(
            matches!(children.as_slice(), [Node::Located { inner, .. }]
                if matches!(inner.as_ref(), Node::Paragraph { text } if text == "in-figure callout")),
            "{children:?}"
        );
        let mut doc = docling_core::DoclingDocument::new("t");
        doc.set_nodes(nodes);
        let md = doc.export_to_markdown();
        assert!(md.contains("axis label"), "{md}");
        assert!(!md.contains("in-figure callout"), "{md}");
        let json = doc.export_to_json_value();
        let pic = &json["pictures"][0];
        let child = pic["children"][0]["$ref"].as_str().expect("a child ref");
        let idx: usize = child.rsplit('/').next().unwrap().parse().unwrap();
        assert_eq!(json["texts"][idx]["text"], "in-figure callout");
        assert_eq!(json["texts"][idx]["parent"]["$ref"], "#/pictures/0");
        assert_eq!(json["texts"][idx]["content_layer"], "body");
    }

    /// docling#3906's concern, pinned on our side: a picture detected fully
    /// inside a table region must survive the containment drop (upstream now
    /// attaches it to the table's cell; we keep it as a body sibling — either
    /// way it must not vanish). The text region inside the same table is the
    /// control: regulars are the ones the drop swallows.
    #[test]
    fn picture_inside_a_table_region_survives_the_containment_drop() {
        let mut regions = vec![
            region("table", 0.9, 0.0, 0.0, 200.0, 200.0),
            region("picture", 0.9, 20.0, 20.0, 120.0, 120.0),
            region("text", 0.9, 20.0, 140.0, 180.0, 180.0),
        ];
        super::drop_contained_regulars(&mut regions);
        let labels: Vec<&str> = regions.iter().map(|r| r.label).collect();
        assert_eq!(
            labels,
            ["table", "picture"],
            "the in-table picture stays; the in-table regular is the special's child"
        );
    }

    /// Caption pairing (#265, #813) is docling's `_find_to_captions`: a
    /// caption binds a graphic in the unbroken run next to it in the region
    /// sequence — above-caption and below-caption both work, and geometry
    /// only ranks (a same-page caption in the other column of a two-column
    /// layout is *not* adjacent, however close its box is). A caption
    /// separated from its graphic by a text paragraph stays unattached; one
    /// between two graphics goes to the nearer, a tie to the one above.
    #[test]
    fn captions_pair_by_reading_order_adjacency() {
        // caption → table (above-caption), then table → caption (below-caption),
        // then a caption fenced off by a paragraph, then one between two tables.
        let regions = vec![
            region("text", 0.9, 0.0, 0.0, 100.0, 10.0), // 0 body text
            region("caption", 0.9, 0.0, 12.0, 60.0, 20.0), // 1 above-caption
            region("table", 0.9, 20.0, 22.0, 90.0, 60.0), // 2 ← pairs with 1
            region("table", 0.9, 0.0, 70.0, 100.0, 110.0), // 3 ← pairs with 4
            region("caption", 0.9, 0.0, 112.0, 60.0, 120.0), // 4 below-caption
            region("text", 0.9, 0.0, 130.0, 100.0, 140.0), // 5 body text
            region("caption", 0.9, 0.0, 142.0, 60.0, 150.0), // 6 fenced by 5/7
            region("text", 0.9, 0.0, 152.0, 100.0, 162.0), // 7 body text
            region("table", 0.9, 0.0, 170.0, 100.0, 200.0), // 8 ← tie, above wins
            region("caption", 0.9, 0.0, 202.0, 60.0, 210.0), // 9 2 pt from both
            region("table", 0.9, 0.0, 212.0, 100.0, 240.0), // 10 unpaired
            region("page_footer", 0.9, 0.0, 250.0, 100.0, 260.0), // 11 furniture
        ];
        let pairs = super::pair_graphic_captions(&regions);
        assert_eq!(pairs[2], Some(1), "caption directly above its table pairs");
        assert_eq!(pairs[3], Some(4), "caption directly below its table pairs");
        assert!(
            !pairs.contains(&Some(6)),
            "a text paragraph between caption and table breaks the bond"
        );
        assert_eq!(pairs[8], Some(9), "equal gaps go to the preceding graphic");
        assert_eq!(pairs[10], None);
        assert!(
            pairs.iter().filter(|p| p.is_some()).count() == 3,
            "{pairs:?}"
        );
    }

    /// #813: a `Figure N:` label printed *above* its figure (DP-Bench
    /// 01030000000036: caption [40,255,287,266] over picture [118,277,423,469])
    /// binds the picture; the old geometric matcher only looked below. A
    /// caption below a code block binds too (docling's run is label-blind).
    #[test]
    fn a_caption_above_its_picture_binds() {
        let regions = vec![
            region("section_header", 0.9, 40.0, 200.0, 300.0, 215.0),
            region("text", 0.9, 40.0, 220.0, 500.0, 250.0),
            region("caption", 0.93, 40.0, 255.0, 287.0, 266.0), // 2
            region("picture", 0.98, 118.0, 277.0, 423.0, 469.0), // 3 ← 2
            region("text", 0.9, 40.0, 480.0, 500.0, 520.0),
            region("code", 0.9, 40.0, 530.0, 500.0, 600.0), // 5 ← 6
            region("caption", 0.9, 40.0, 604.0, 300.0, 614.0), // 6
        ];
        let pairs = super::pair_graphic_captions(&regions);
        assert_eq!(pairs[3], Some(2));
        assert_eq!(pairs[5], Some(6));
    }

    /// Within a run the *nearest* graphic wins, not the adjacent one in the
    /// sequence; and the matching augments: a caption whose first choice is
    /// held by a caption that can rehouse itself displaces it, so no figure
    /// ends up orphaned while another holds a caption it did not need.
    #[test]
    fn captions_rank_by_gap_and_displace_rehousable_claims() {
        // P1 and P2 are an unbroken run; C1 under it sits right below P2
        // (gap 2) and far from P1 (gap 62), so it takes P2, not the run's
        // first graphic.
        let regions = vec![
            region("picture", 0.9, 0.0, 0.0, 100.0, 50.0),   // 0 P1
            region("picture", 0.9, 0.0, 60.0, 100.0, 110.0), // 1 P2
            region("caption", 0.9, 0.0, 112.0, 100.0, 120.0), // 2 C1: P2 (2) < P1 (62)
        ];
        let pairs = super::pair_graphic_captions(&regions);
        assert_eq!(pairs, vec![None, Some(2), None]);

        // C1 above the run prefers P1 (gap 2) over P2 (62); C2 below the run
        // reaches P2 (2) then P1 (62). Each gets its nearest.
        let regions = vec![
            region("caption", 0.9, 0.0, 0.0, 100.0, 8.0),     // 0 C1
            region("picture", 0.9, 0.0, 10.0, 100.0, 50.0),   // 1 P1
            region("picture", 0.9, 0.0, 60.0, 100.0, 110.0),  // 2 P2
            region("caption", 0.9, 0.0, 112.0, 100.0, 120.0), // 3 C2
        ];
        let pairs = super::pair_graphic_captions(&regions);
        assert_eq!(pairs, vec![None, Some(0), Some(3), None]);

        // Augmenting path: C1 (between P1 and P2, nearer P2) takes P2 first;
        // C2 below reaches only P2 and displaces C1, which rehouses on P1.
        let regions = vec![
            region("picture", 0.9, 0.0, 0.0, 100.0, 50.0),   // 0 P1
            region("caption", 0.9, 0.0, 70.0, 100.0, 78.0),  // 1 C1: P2 (2) < P1 (20)
            region("picture", 0.9, 0.0, 80.0, 100.0, 120.0), // 2 P2
            region("caption", 0.9, 0.0, 122.0, 100.0, 130.0), // 3 C2: P2 only
        ];
        let pairs = super::pair_graphic_captions(&regions);
        assert_eq!(pairs, vec![Some(1), None, Some(3), None]);

        // No graphic can be freed: the first claim stands, the second stays loose.
        let regions = vec![
            region("caption", 0.9, 0.0, 0.0, 100.0, 8.0),   // 0 C1
            region("picture", 0.9, 0.0, 10.0, 100.0, 50.0), // 1 P1
            region("caption", 0.9, 0.0, 52.0, 100.0, 60.0), // 2 C2
        ];
        let pairs = super::pair_graphic_captions(&regions);
        assert_eq!(pairs, vec![None, Some(0), None]);
    }

    #[test]
    fn caption_labels_are_recognized() {
        for t in [
            "Table 5: Prediction Performance",
            "Figure 2.1: Surveyed MSMEs",
            "Fig. 3: Overview",
            "Table 1. Pour volume by month (m3)",
            "  Figure 12a. Left panel",
            "Listing 4: main.rs",
        ] {
            assert!(super::is_caption_label(t), "{t}");
        }
        for t in [
            "Table 5 shows the results",
            "Tables 5: and 6:",
            "Figure",
            "Figure: no number",
            "table 5: lowercase",
            "Table : no number",
        ] {
            assert!(!super::is_caption_label(t), "{t}");
        }
    }

    /// 2206.01062's Table 5 caption: a four-line `text` block the model did
    /// not call `caption`, 22 pt above its table, becomes one; the same block
    /// with a paragraph between it and the table, or without the label's
    /// punctuation, stays text.
    #[test]
    fn a_labelled_text_block_beside_a_graphic_becomes_a_caption() {
        let cells = vec![
            cell(
                "Table 5: Prediction Performance of a network",
                54.0,
                87.0,
                296.0,
                100.0,
            ),
            cell("across the datasets.", 54.0, 100.0, 200.0, 113.0),
            cell("In this section we discuss", 54.0, 400.0, 296.0, 412.0),
        ];
        let mut regions = vec![
            region("text", 0.99, 54.0, 87.0, 296.0, 150.0),
            region("table", 0.99, 73.0, 172.0, 275.0, 340.0),
            region("text", 0.99, 54.0, 400.0, 296.0, 500.0),
        ];
        super::promote_labelled_captions(&mut regions, &cells);
        assert_eq!(regions[0].label, "caption");
        assert_eq!(regions[2].label, "text");

        // A paragraph between the label and the table breaks the adjacency.
        let mut regions = vec![
            region("text", 0.99, 54.0, 87.0, 296.0, 150.0),
            region("text", 0.99, 54.0, 152.0, 296.0, 170.0),
            region("table", 0.99, 73.0, 172.0, 275.0, 340.0),
        ];
        super::promote_labelled_captions(&mut regions, &cells);
        assert_eq!(regions[0].label, "text");

        // `Table 5 shows …` is prose.
        let cells = vec![cell("Table 5 shows the results", 54.0, 87.0, 296.0, 100.0)];
        let mut regions = vec![
            region("text", 0.99, 54.0, 87.0, 296.0, 150.0),
            region("table", 0.99, 73.0, 172.0, 275.0, 340.0),
        ];
        super::promote_labelled_captions(&mut regions, &cells);
        assert_eq!(regions[0].label, "text");
    }

    /// Side-by-side figures (`tests/snapshots/latex/…/swa.pdf`): three
    /// pictures in a row, their three captions in a row under them. docling's
    /// run rule binds only the first caption (the one before each other
    /// caption breaks its run); the extension gives the other two the
    /// unclaimed picture each sits under. A caption whose run is broken by
    /// *text* (2206.01062's Figure 4 behind a hash line) stays loose, as
    /// docling leaves it.
    #[test]
    fn side_by_side_figure_captions_bind_their_own_picture() {
        let regions = vec![
            region("picture", 0.8, 9.0, 2.0, 367.0, 347.0),   // 0
            region("picture", 0.7, 423.0, 3.0, 718.0, 346.0), // 1
            region("picture", 0.7, 756.0, 13.0, 1040.0, 341.0), // 2
            region("caption", 0.6, 128.0, 371.0, 315.0, 392.0), // 3 ← under 0
            region("caption", 0.6, 425.0, 371.0, 713.0, 396.0), // 4 ← under 1
            region("caption", 0.6, 785.0, 371.0, 1069.0, 397.0), // 5 ← under 2
        ];
        let pairs = super::pair_graphic_captions(&regions);
        assert_eq!(pairs[..3], [Some(3), Some(4), Some(5)]);

        let regions = vec![
            region("picture", 0.9, 316.0, 82.0, 564.0, 459.0),
            region("text", 0.9, 400.0, 458.0, 476.0, 461.0), // a hash line
            region("caption", 0.9, 318.0, 473.0, 559.0, 504.0),
        ];
        assert_eq!(
            super::pair_graphic_captions(&regions),
            vec![None, None, None]
        );
    }

    /// A colored terms-and-conditions panel detected as `picture` demotes into
    /// per-paragraph `text` regions (the blank line between C.7 and C.8 splits
    /// them); a chart whose only text is a few narrow axis labels keeps its
    /// crop untouched.
    #[test]
    fn text_panels_demote_to_paragraphs_but_charts_keep_their_crop() {
        let cell = |text: &str, l: f32, t: f32, r: f32, b: f32| TextCell {
            text: text.to_string(),
            l,
            t,
            r,
            b,
        };
        let panel = Region {
            label: "picture",
            score: 0.9,
            l: 0.0,
            t: 0.0,
            r: 100.0,
            b: 100.0,
        };
        // Three tight lines, a blank-line gap, two more: two paragraphs.
        let cells = vec![
            cell(
                "C.7. Wenn Sie diesen Vertrag widerrufen,",
                5.0,
                10.0,
                95.0,
                18.0,
            ),
            cell(
                "haben wir Ihnen alle Zahlungen, die wir",
                5.0,
                20.0,
                95.0,
                28.0,
            ),
            cell(
                "von Ihnen erhalten haben, zurückzuzahlen.",
                5.0,
                30.0,
                90.0,
                38.0,
            ),
            cell(
                "C.8. Wir können die Rückzahlung verweigern,",
                5.0,
                52.0,
                95.0,
                60.0,
            ),
            cell(
                "bis wir die Waren wieder zurückerhalten haben.",
                5.0,
                62.0,
                92.0,
                70.0,
            ),
        ];
        let mut regions = vec![panel.clone()];
        super::recover_text_panels(&mut regions, &cells);
        assert_eq!(
            regions.iter().map(|r| r.label).collect::<Vec<_>>(),
            ["text", "text"],
            "dense panel must demote into one text region per paragraph"
        );
        assert!(regions[0].b < regions[1].t, "paragraphs split at the gap");
        // Sparse narrow labels (a chart): picture survives.
        let labels = vec![
            cell("0", 5.0, 90.0, 8.0, 95.0),
            cell("50", 5.0, 50.0, 10.0, 55.0),
            cell("100", 5.0, 10.0, 12.0, 15.0),
            cell("t, s", 45.0, 96.0, 55.0, 100.0),
        ];
        let mut regions = vec![panel];
        super::recover_text_panels(&mut regions, &labels);
        assert_eq!(
            regions.iter().map(|r| r.label).collect::<Vec<_>>(),
            ["picture"]
        );
    }

    /// An uncaptioned chart on a scanned page whose title, axis labels, and
    /// OCR boxes over the plot area are dense and wide enough to pass the
    /// coverage/width gates still keeps its crop: its line heights are ragged
    /// (title face vs tick labels vs bar-area OCR), failing the uniform-leading
    /// gate — a real text panel is set with constant leading (#173).
    #[test]
    fn dense_titled_chart_keeps_its_crop() {
        let cell = |text: &str, l: f32, t: f32, r: f32, b: f32| TextCell {
            text: text.to_string(),
            l,
            t,
            r,
            b,
        };
        let chart = Region {
            label: "picture",
            score: 0.9,
            l: 0.0,
            t: 0.0,
            r: 100.0,
            b: 100.0,
        };
        // Five wide lines at wildly different heights: a 12-pt title, 20-pt OCR
        // boxes over the bars, 4–5-pt tick/axis labels. Coverage and median
        // width both clear the panel thresholds.
        let cells = vec![
            cell("Underground Water Storage", 10.0, 5.0, 90.0, 17.0),
            cell("aquifer recharge zone", 15.0, 30.0, 75.0, 50.0),
            cell("confined | unconfined | perched", 12.0, 55.0, 80.0, 59.0),
            cell("saturated thickness", 8.0, 70.0, 60.0, 90.0),
            cell("distance from well, km", 20.0, 92.0, 85.0, 97.0),
        ];
        let mut regions = vec![chart];
        super::recover_text_panels(&mut regions, &cells);
        assert_eq!(
            regions.iter().map(|r| r.label).collect::<Vec<_>>(),
            ["picture"],
            "ragged line heights mark a figure, not a text panel"
        );
    }

    /// docling serializes a cluster's cells in docling-parse index order
    /// (`_sort_cells`) and joins them with `PageAssembleModel.sanitize_text`:
    /// a space after every line except one ending in `-`, which either fuses a
    /// wrapped word (alnum on both sides — dash dropped) or glues verbatim (a
    /// bare `-` cell: `[0000` `-` `0002` → `[0000 -0002`, the 2305 ORCID line;
    /// `-` + `"C" cell -` + `a new table cell` → `-"C" cell a new table cell`,
    /// its OTSL list). Verified against the corpus: pure index order beats any
    /// geometric re-sort (normal_4pages' heading numerals paint after their
    /// text and belong last: `## 들어가며 1`).
    #[test]
    fn cells_join_in_index_order_with_sanitize_text_rules() {
        let cell = |text: &str, l: f32, t: f32, r: f32, b: f32| TextCell {
            text: text.to_string(),
            l,
            t,
            r,
            b,
        };
        let region = Region {
            label: "text",
            score: 1.0,
            l: 0.0,
            t: 95.0,
            r: 200.0,
            b: 130.0,
        };
        // ORCID superscript: a bare dash cell is a *detached* dash — kept, and
        // since docling#4052 (2.122) it joins with the ordinary space on both
        // sides (`[0000 -0002 -6960]` before that fix).
        let orcid = vec![
            cell("[0000", 10.0, 100.0, 30.0, 110.0),
            cell("−", 30.0, 100.0, 34.0, 110.0),
            cell("0002", 34.0, 100.0, 50.0, 110.0),
            cell("−", 50.0, 100.0, 54.0, 110.0),
            cell("6960]", 54.0, 100.0, 70.0, 110.0),
        ];
        assert_eq!(super::region_text(&region, &orcid), "[0000 - 0002 - 6960]");
        // Wrapped word: dash dropped, lines fused (both boundary words alnum).
        let wrapped = vec![
            cell("platforms-", 10.0, 100.0, 60.0, 110.0),
            cell("reflects the design", 10.0, 112.0, 90.0, 122.0),
        ];
        assert_eq!(
            super::region_text(&region, &wrapped),
            "platformsreflects the design"
        );
        // Dash-ending lines that are *detached* dashes (a bare bullet cell, a
        // `cell -` separator): the dash stays and the lines join with a space
        // — docling#4052; before it they glued (`-"C" cell a new table cell`,
        // 2305's OTSL list bullets).
        let otsl = vec![
            cell("–", 10.0, 100.0, 14.0, 110.0),
            cell("\"C\" cell -", 16.0, 100.0, 60.0, 110.0),
            cell("a new table cell", 10.0, 112.0, 80.0, 122.0),
        ];
        assert_eq!(
            super::region_text(&region, &otsl),
            "- \"C\" cell - a new table cell"
        );
        // Index order is authoritative — no geometric re-sort.
        let numeral = vec![
            cell("들어가며", 30.0, 100.0, 80.0, 110.0),
            cell("1", 10.0, 98.0, 25.0, 112.0), // big numeral painted last
        ];
        assert_eq!(super::region_text(&region, &numeral), "들어가며 1");
    }

    /// #1129: the issue page's table, as the text layer handed it over when
    /// the font's metrics were taken unscaled (a face without a cap height
    /// still is). Its headings are Cambria Bold (honest metrics, 12 pt
    /// boxes); the body is Cambria regular, whose declared ascent and descent
    /// put every line in a 50 pt box on lines 10.5 pt apart. Rows clustered
    /// by those heights held three or four lines each, in box-top order —
    /// the second body line ahead of the heading over it. By the line each
    /// cell really is, the grid is the table's lines, in order, in their two
    /// columns.
    #[test]
    fn geometric_table_reads_a_tall_box_font_line_by_line() {
        let cells = vec![
            cell("Reagents", 77.6, 374.5, 115.5, 386.6),
            cell("Supplies and Equipment", 311.4, 374.5, 411.9, 386.6),
            cell("At each student station:", 77.6, 385.5, 166.2, 397.4),
            cell(
                "Resuspended DNA or ethanol precipitates from Part 1*",
                77.6,
                377.4,
                288.0,
                427.7,
            ),
            cell("To be shared by all groups:", 77.6, 420.5, 178.3, 432.5),
            cell("“Evidence A” DNA*", 77.6, 412.5, 150.6, 462.7),
            cell("“Evidence B” DNA*", 77.6, 423.0, 150.5, 473.2),
            cell("Microcentrifuge tube rack", 311.4, 366.9, 411.1, 417.1),
            cell("3 1.5-mL microcentrifuge tubes", 311.4, 377.4, 437.0, 427.7),
            cell("Micropipet tips", 311.4, 388.0, 370.2, 438.2),
            cell(
                "Beaker or similar container for waste",
                311.4,
                398.5,
                454.5,
                448.8,
            ),
            cell(
                "Beaker or similar container filled with ice",
                311.4,
                409.1,
                470.6,
                459.3,
            ),
        ];
        let table = region("table", 0.99, 71.4, 366.0, 539.9, 488.8);
        let grid = super::reconstruct_table(&table, &cells);
        let column = |ci: usize| -> Vec<&str> {
            grid.iter()
                .map(|r| r[ci].as_str())
                .filter(|c| !c.is_empty())
                .collect()
        };
        assert_eq!(
            column(0),
            [
                "Reagents",
                "At each student station:",
                "Resuspended DNA or ethanol precipitates from Part 1*",
                "To be shared by all groups:",
                "“Evidence A” DNA*",
                "“Evidence B” DNA*",
            ],
            "{grid:?}"
        );
        assert_eq!(
            column(1),
            [
                "Supplies and Equipment",
                "Microcentrifuge tube rack",
                "3 1.5-mL microcentrifuge tubes",
                "Micropipet tips",
                "Beaker or similar container for waste",
                "Beaker or similar container filled with ice",
            ],
            "{grid:?}"
        );
        assert_eq!(grid[0], ["Reagents", "Supplies and Equipment"]);

        // An honest box is used as it is: the line it claims is the line.
        let honest = cell("Supplies and Equipment", 311.4, 374.5, 411.9, 386.6);
        assert_eq!(super::line_height(&honest), 386.6 - 374.5);
        assert_eq!(super::line_top(&honest), 374.5);

        // That grid is a row per line of a table that has two rows, and it is
        // dense enough to pass for reliable. Its rows give it away: the two
        // columns' lines run at their own pace, and the pairs are askew.
        assert!(super::geometric_table_is_reliable(&grid), "{grid:?}");
        assert!(!super::geometric_rows_share_lines(&table, &cells));
    }

    /// The other side of [`super::geometric_rows_share_lines`]: a table whose
    /// rows are lines — every cell of a row on one baseline, the label in a
    /// bold face whose box is a little taller than the values' — is what the
    /// geometric grid reads exactly, and stays off TableFormer.
    #[test]
    fn rows_on_one_line_are_trusted() {
        let mut cells = Vec::new();
        for (i, (label, a, b)) in [
            ("Model", "Simple", "Complex"),
            ("Tabula", "78.0", "57.8"),
            ("Camelot", "80.0", "66.0"),
            ("TableFormer", "95.4", "90.1"),
        ]
        .into_iter()
        .enumerate()
        {
            let y = 100.0 + 14.0 * i as f32;
            // Bold label: a 12.1 pt box; regular values: 11.2 pt, centred
            // half a point lower.
            cells.push(cell(
                label,
                60.0,
                y,
                60.0 + 5.0 * label.len() as f32,
                y + 12.1,
            ));
            cells.push(cell(
                a,
                160.0,
                y + 0.9,
                160.0 + 5.0 * a.len() as f32,
                y + 12.1,
            ));
            cells.push(cell(
                b,
                230.0,
                y + 0.9,
                230.0 + 5.0 * b.len() as f32,
                y + 12.1,
            ));
        }
        let table = region("table", 0.99, 55.0, 95.0, 290.0, 160.0);
        let grid = super::reconstruct_table(&table, &cells);
        assert_eq!(grid.len(), 4, "{grid:?}");
        assert_eq!(grid[3], ["TableFormer", "95.4", "90.1"]);
        assert!(super::geometric_table_is_reliable(&grid));
        assert!(super::geometric_rows_share_lines(&table, &cells));
    }

    /// The geometric-reliability gate, on the two shapes it has to tell apart.
    #[test]
    fn geometric_reliability_rejects_split_column_grids() {
        let g = |rows: &[&[&str]]| -> Vec<Vec<String>> {
            rows.iter()
                .map(|r| r.iter().map(|c| c.to_string()).collect())
                .collect()
        };
        // A genuine grid: dense, every column carrying entries. Nothing for
        // TableFormer to improve, so geometry is used as-is.
        assert!(super::geometric_table_is_reliable(&g(&[
            &["Datum", "Leistung", "Anzahl", "Kosten"],
            &["04.07", "Internet", "1", "40.30"],
            &["04.07", "Telefon", "2", "8.06"],
        ])));
        // The left-edge split artefact (the shape a scanned invoice produced):
        // one real label column plus values scattered across three sparse ones.
        assert!(!super::geometric_table_is_reliable(&g(&[
            &["www.magenta.at/faq", "", "", ""],
            &["Serviceteam", "", "", ""],
            &["Telefon", "0676/2000", "", ""],
            &["Kundennummer", "", "", "1.21699482"],
            &["Rechnungsnummer", "", "922769430725", ""],
            &["Rechnungsdatum", "", "", "04.07.2025"],
        ])));
        // A column only one row ever uses is a split artefact even when the
        // grid is otherwise dense.
        assert!(!super::geometric_table_is_reliable(&g(&[
            &["a", "b", ""],
            &["c", "d", ""],
            &["e", "f", "g"],
        ])));
        // Degenerate shapes are never vouched for — TableFormer may recover
        // structure a collapsed reconstruction lost.
        assert!(!super::geometric_table_is_reliable(&g(&[&[
            "only one column"
        ]])));
        assert!(!super::geometric_table_is_reliable(&[]));
    }

    /// #1120: without formula enrichment a formula region is still docling's
    /// `formula` item — `text` empty, `orig` the raw glyph text, `prov` the
    /// page and box — and only the Markdown prints the placeholder. It used
    /// to be a bare placeholder paragraph: a `text` item with no `prov` and
    /// the raw text gone. With enrichment the item carries the LaTeX, and
    /// its charspan is still `orig`'s length, as docling stamps it.
    #[test]
    fn a_formula_region_is_a_formula_item_with_or_without_enrichment() {
        let orig = "mf (y) = ∫ U p(y | u)f(u) dµ(u), y ∈ Y , (1)";
        let cells = vec![
            cell("An introductory sentence.", 100.0, 380.0, 400.0, 392.0),
            cell(orig, 193.0, 426.0, 523.0, 453.0),
        ];
        let regions = || {
            vec![
                region("text", 0.9, 99.0, 379.0, 401.0, 393.0),
                region("formula", 0.9, 192.0, 425.0, 524.0, 454.0),
            ]
        };
        let convert = |enrichment: Option<super::Enrichment>| {
            let page = PdfPage::from_cells(612.0, 792.0, 2.0, cells.clone());
            let (mut nodes, _) =
                super::assemble_page(&page, regions(), &[None, None], &[None, enrichment], None);
            // The document-level collector stamps the page number.
            for n in &mut nodes {
                if let Node::PageInfo { page_no, .. } = n {
                    *page_no = 2;
                }
            }
            let mut doc = docling_core::DoclingDocument::new("t");
            doc.set_nodes(nodes);
            doc
        };

        let doc = convert(None);
        assert!(
            doc.nodes().iter().any(|n| matches!(
                n,
                Node::Formula { latex, orig: o, location: Some(_) } if latex.is_empty() && o == orig
            )),
            "{:?}",
            doc.nodes()
        );
        assert_eq!(
            doc.export_to_markdown().trim(),
            "An introductory sentence.\n\n<!-- formula-not-decoded -->"
        );
        let json = doc.export_to_json_value();
        let texts = json["texts"].as_array().unwrap();
        assert!(
            texts
                .iter()
                .all(|t| !t["text"].as_str().unwrap().contains("formula-not-decoded")),
            "the placeholder is Markdown, not an item's text"
        );
        let item = texts.iter().find(|t| t["label"] == "formula").unwrap();
        assert_eq!(item["text"], "");
        assert_eq!(item["orig"], orig);
        let prov = &item["prov"][0];
        assert_eq!(prov["page_no"], 2);
        assert_eq!(prov["charspan"][1], orig.chars().count());
        let bbox = &prov["bbox"];
        assert_eq!(bbox["coord_origin"], "BOTTOMLEFT");
        // The region's box on the 0–511 grid: within a point or so.
        for (key, want) in [("l", 193.0), ("r", 523.0), ("t", 366.0), ("b", 339.0)] {
            let got = bbox[key].as_f64().unwrap();
            assert!((got - want).abs() < 2.0, "{key}: {got} vs {want}");
        }

        let doc = convert(Some(super::Enrichment::Formula {
            latex: "m_f(y) = \\int_U p(y|u) f(u)\\,d\\mu(u)".into(),
        }));
        assert!(doc.export_to_markdown().contains("$$m_f(y) = \\int_U"));
        let json = doc.export_to_json_value();
        let item = json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["label"] == "formula")
            .unwrap();
        assert!(item["text"].as_str().unwrap().starts_with("m_f(y)"));
        assert_eq!(item["orig"], orig);
        assert_eq!(item["prov"][0]["charspan"][1], orig.chars().count());
    }

    /// #1114: a table pasted as an image has no text-layer cell, and the page
    /// is converted without OCR. The caption above it is ordinary text, and
    /// the caption matcher hands it to the table — which the emit loop then
    /// skipped for having no text, so the caption went with it. docling keeps
    /// the table as an empty `TableItem` (no rows: TableFormer's structure
    /// matched no word) carrying its caption; so does the port, whether
    /// TableFormer predicted a grid of blank cells or nothing at all. A
    /// table with text is untouched, and a text-less paragraph box is still
    /// nothing to emit.
    /// docling#5538's decode skip: a table box no non-blank cell touches
    /// skips TableFormer; one a word only grazes still decodes.
    #[test]
    fn table_box_has_text_needs_a_touching_non_blank_cell() {
        let table = region("table", 0.9, 100.0, 100.0, 300.0, 200.0);
        let inside = [cell("Total", 110.0, 110.0, 150.0, 120.0)];
        let blank = [cell("   ", 110.0, 110.0, 150.0, 120.0)];
        let outside = [cell("Note", 110.0, 210.0, 150.0, 220.0)];
        let grazing = [cell("Below", 110.0, 195.0, 150.0, 205.0)];
        let has = |cells: &[TextCell]| super::table_box_has_text(&table, &[&[], cells]);
        assert!(has(&inside));
        assert!(!has(&blank));
        assert!(!has(&outside));
        assert!(has(&grazing));
        assert!(!super::table_box_has_text(&table, &[]));
    }

    #[test]
    fn a_table_without_text_keeps_its_place_and_its_caption() {
        let caption_text = "Table 1 - Decision matrix for risk insurance";
        let cells = vec![
            cell(
                "Think about the consequences before you act.",
                57.0,
                560.0,
                407.0,
                572.0,
            ),
            cell(caption_text, 192.0, 631.0, 403.0, 643.0),
        ];
        let regions = || {
            vec![
                region("text", 0.9, 57.0, 559.0, 408.0, 573.0),
                region("caption", 0.88, 192.0, 631.0, 403.0, 643.0),
                region("table", 0.98, 59.0, 654.0, 560.0, 785.0),
                // A paragraph box over nothing: no item.
                region("text", 0.9, 57.0, 300.0, 400.0, 320.0),
                // A logo inside the table, in its first blank cell: it stays
                // a picture (it used to be nested into the blank grid's cell
                // and vanish with the empty table).
                region("picture", 0.9, 62.0, 657.0, 180.0, 685.0),
            ]
        };
        // TableFormer's 4 × 4 structure over the picture of a table: every
        // cell blank.
        let blank_grid = super::TableGrid {
            rows: vec![vec![String::new(); 4]; 4],
            cells: (0..16)
                .map(|i| docling_core::TableCell {
                    text: String::new(),
                    bbox: Some([60.0, 655.0, 185.0, 687.0]),
                    start_row: i / 4,
                    start_col: i % 4,
                    row_span: 1,
                    col_span: 1,
                    column_header: i < 4,
                    row_header: false,
                    row_section: false,
                })
                .collect(),
        };
        for grid in [Some(blank_grid), None] {
            let page = PdfPage::from_cells(595.0, 842.0, 2.0, cells.clone());
            let (nodes, _) = super::assemble_page(
                &page,
                regions(),
                &[None, None, grid, None, None],
                &[None, None, None, None, None],
                None,
            );
            let pictures = nodes
                .iter()
                .filter(|n| matches!(n, Node::Located { inner, .. } if matches!(**inner, Node::Picture { .. })))
                .count();
            assert_eq!(pictures, 1, "the logo stays a picture: {nodes:?}");
            let tables: Vec<&docling_core::Table> = nodes
                .iter()
                .filter_map(|n| match n {
                    Node::Located { inner, .. } => match &**inner {
                        Node::Table(t) => Some(t),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            assert_eq!(tables.len(), 1, "the table is an item: {nodes:?}");
            let table = tables[0];
            assert!(table.rows.is_empty(), "no rows: {:?}", table.rows);
            assert!(table.cells.as_ref().is_none_or(Vec::is_empty));
            assert_eq!(table.caption.as_deref(), Some(caption_text));
            assert!(table.caption_location.is_some());

            let mut doc = docling_core::DoclingDocument::new("t");
            doc.set_nodes(nodes);
            let md = doc.export_to_markdown();
            assert_eq!(
                md.trim(),
                format!(
                    "Think about the consequences before you act.\n\n{caption_text}\n\n<!-- image -->"
                ),
                "the caption and the logo print, the empty grid does not"
            );
            let json = doc.export_to_json_value();
            let t = &json["tables"][0];
            assert_eq!(t["data"]["num_rows"], 0);
            assert_eq!(t["data"]["num_cols"], 0);
            assert_eq!(t["data"]["table_cells"].as_array().map(Vec::len), Some(0));
            assert_eq!(t["captions"].as_array().map(Vec::len), Some(1));
            let caption = json["texts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["label"] == "caption")
                .expect("a caption item");
            assert_eq!(caption["text"], caption_text);
            assert_eq!(caption["parent"]["$ref"], "#/tables/0");
        }

        // A table with words keeps its grid.
        let mut cells = cells;
        cells.push(cell("Factors", 70.0, 660.0, 120.0, 672.0));
        cells.push(cell("Insurance", 330.0, 660.0, 400.0, 672.0));
        let page = PdfPage::from_cells(595.0, 842.0, 2.0, cells);
        let (nodes, _) = super::assemble_page(
            &page,
            regions(),
            &[None, None, None, None],
            &[None, None, None, None],
            None,
        );
        let mut doc = docling_core::DoclingDocument::new("t");
        doc.set_nodes(nodes);
        let md = doc.export_to_markdown();
        assert!(md.contains("Factors") && md.contains(caption_text), "{md}");
    }

    /// A `picture` region is cropped out of the rendered page, whatever built
    /// that page. The browser pipeline (#157) has no pdfium but does hand over
    /// the rasterized bitmap through `from_cells_with_image`, so it must get
    /// the same figure bytes the native path does — that is what makes
    /// `images = "embedded"` inline real pixels instead of a placeholder.
    #[cfg(feature = "ocr-prep")]
    #[test]
    fn picture_regions_are_cropped_from_a_host_supplied_page_image() {
        let mut img = image::RgbImage::new(200, 200);
        // Paint the figure area so the crop is distinguishable from the page.
        for y in 100..160 {
            for x in 20..120 {
                img.put_pixel(x, y, image::Rgb([255, 0, 0]));
            }
        }
        // scale 2.0: the region is in page points, the bitmap in pixels.
        let page = PdfPage::from_cells_with_image(100.0, 100.0, 2.0, Vec::new(), img);
        let region = Region {
            label: "picture",
            score: 0.9,
            l: 10.0,
            t: 50.0,
            r: 60.0,
            b: 80.0,
        };
        let (nodes, _) = super::assemble_page(&page, vec![region], &[None], &[None], None);
        // Layout-derived nodes carry provenance, so the picture arrives wrapped.
        let image = nodes
            .iter()
            .find_map(|n| match n {
                Node::Located { inner, .. } => match &**inner {
                    Node::Picture { image, .. } => image.as_ref(),
                    _ => None,
                },
                Node::Picture { image, .. } => image.as_ref(),
                _ => None,
            })
            .expect("a picture node with cropped pixels");
        assert_eq!(image.mimetype, "image/png");
        assert_eq!((image.width, image.height), (100, 60), "region × scale");
        assert!(!image.data.is_empty(), "PNG bytes were encoded");
    }

    /// #1388: docling's `_match_hyperlink` runs on every text element — a
    /// list item, a paragraph and a caption whose box a link annotation
    /// covers carry the link (Markdown `[text](uri)`, JSON `hyperlink` with
    /// the raw `text`); one the link covers too little of stays plain. Only
    /// footnotes were linked before, so the reporter's slides lost all seven.
    #[cfg(feature = "ocr-prep")]
    #[test]
    fn link_annotations_link_list_items_paragraphs_and_captions() {
        let line = |text: &str, t: f32| cell(text, 50.0, t, 300.0, t + 12.0);
        let annot = |t: f32, uri: &str| LinkAnnot {
            l: 40.0,
            t: t - 2.0,
            r: 320.0,
            b: t + 14.0,
            uri: uri.into(),
        };
        let mut page = PdfPage::from_cells(
            600.0,
            800.0,
            2.0,
            vec![
                line("• See FDA website at:", 100.0),
                line("Plain paragraph text", 200.0),
                line("Linked paragraph text", 300.0),
                line("Figure 1. Linked caption", 400.0),
                line("Barely linked text", 500.0),
            ],
        );
        page.links = vec![
            annot(100.0, "https://www.fda.gov/media/128446/download"),
            annot(300.0, "https://example.org"),
            annot(400.0, "https://example.org/fig"),
            LinkAnnot {
                l: 40.0,
                t: 498.0,
                r: 80.0,
                b: 514.0,
                uri: "https://example.org/barely".into(),
            },
        ];
        let box_at = |label, t: f32| region(label, 0.9, 48.0, t - 1.0, 302.0, t + 13.0);
        let regions = vec![
            box_at("list_item", 100.0),
            box_at("text", 200.0),
            box_at("text", 300.0),
            box_at("caption", 400.0),
            box_at("text", 500.0),
        ];
        let n = regions.len();
        let (nodes, _) = super::assemble_page(&page, regions, &vec![None; n], &vec![None; n], None);
        let mut doc = docling_core::DoclingDocument::new("t");
        doc.set_nodes(nodes);
        let md = doc.export_to_markdown();
        for line in [
            "- [See FDA website at:](https://www.fda.gov/media/128446/download)",
            "Plain paragraph text",
            "[Linked paragraph text](https://example.org/)",
            "[Figure 1. Linked caption](https://example.org/fig)",
            "Barely linked text",
        ] {
            assert!(md.lines().any(|l| l == line), "missing {line:?} in:\n{md}");
        }
        let json = doc.export_to_json_value();
        let links: Vec<(&str, &str, Option<&str>)> = json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["label"].as_str().unwrap(),
                    t["text"].as_str().unwrap(),
                    t["hyperlink"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            links,
            [
                (
                    "list_item",
                    "See FDA website at:",
                    Some("https://www.fda.gov/media/128446/download")
                ),
                ("text", "Plain paragraph text", None),
                (
                    "text",
                    "Linked paragraph text",
                    Some("https://example.org/")
                ),
                (
                    "caption",
                    "Figure 1. Linked caption",
                    Some("https://example.org/fig")
                ),
                ("text", "Barely linked text", None),
            ]
        );
    }

    /// #1397: a section header a link annotation covers carries the link
    /// too — docling's `_match_hyperlink` matches headings like any text
    /// element: `## [text](uri)` in the Markdown, a `section_header` with the
    /// raw text, `hyperlink` and `level` in the JSON; an unlinked heading is
    /// unchanged. The FDA slides' `· Medication Guides:` heading lost it.
    #[cfg(feature = "ocr-prep")]
    #[test]
    fn link_annotations_link_section_headers() {
        let line = |text: &str, t: f32| cell(text, 50.0, t, 300.0, t + 12.0);
        let mut page = PdfPage::from_cells(
            600.0,
            800.0,
            2.0,
            vec![
                line("· Medication Guides:", 100.0),
                line("Plain heading", 200.0),
            ],
        );
        page.links = vec![LinkAnnot {
            l: 40.0,
            t: 98.0,
            r: 320.0,
            b: 114.0,
            uri: "https://www.fda.gov/drugs/drug-safety-and-availability/medication-guides".into(),
        }];
        let box_at = |label, t: f32| region(label, 0.9, 48.0, t - 1.0, 302.0, t + 13.0);
        let regions = vec![
            box_at("section_header", 100.0),
            box_at("section_header", 200.0),
        ];
        let n = regions.len();
        let (nodes, links) =
            super::assemble_page(&page, regions, &vec![None; n], &vec![None; n], None);
        assert!(
            links.is_empty(),
            "the heading link supersedes its anchors: {links:?}"
        );
        let mut doc = docling_core::DoclingDocument::new("t");
        doc.set_nodes(nodes);
        let md = doc.export_to_markdown();
        for line in [
            "## [· Medication Guides:](https://www.fda.gov/drugs/drug-safety-and-availability/medication-guides)",
            "## Plain heading",
        ] {
            assert!(md.lines().any(|l| l == line), "missing {line:?} in:\n{md}");
        }
        let json = doc.export_to_json_value();
        let heads: Vec<(&str, &str, Option<&str>, u64)> = json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["label"].as_str().unwrap(),
                    t["text"].as_str().unwrap(),
                    t["hyperlink"].as_str(),
                    t["level"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            heads,
            [
                (
                    "section_header",
                    "· Medication Guides:",
                    Some(
                        "https://www.fda.gov/drugs/drug-safety-and-availability/medication-guides"
                    ),
                    1
                ),
                ("section_header", "Plain heading", None, 1),
            ]
        );
    }

    #[test]
    fn link_anchors_split_a_shared_word_cell_between_adjacent_links() {
        // A common header layout: one text run holds several pipe-separated
        // labels, each carrying its own link annotation. Every link must get
        // its own label as the anchor (and the "|" separators must belong to
        // none), not the whole run.
        let annot = |l: f32, r: f32, uri: &str| LinkAnnot {
            l,
            t: 100.0,
            r,
            b: 114.0,
            uri: uri.into(),
        };
        let page = PdfPage {
            width: 600.0,
            height: 800.0,
            scale: 2.0,
            cells: Vec::new(),
            code_cells: Vec::new(),
            checkboxes: Vec::new(),
            bitmaps: Vec::new(),
            shapes: Default::default(),
            // "LinkedIn | GitHub | Credly" = 26 chars over x 100..360.
            line_styles: None,
            word_cells: vec![cell(
                "LinkedIn | GitHub | Credly",
                100.0,
                100.0,
                360.0,
                114.0,
            )],
            image: image::RgbImage::new(1, 1),
            image_layout: None,
            links: vec![
                annot(100.0, 180.0, "https://l"),
                annot(200.0, 260.0, "https://g"),
                annot(290.0, 360.0, "https://c"),
            ],
            rotation: 0,
            keep_typography: false,
            ocr_read: false,
            #[cfg(feature = "ml")]
            dropped_layer: None,
            #[cfg(feature = "render")]
            embedded_images: Vec::new(),
            #[cfg(feature = "ml")]
            pending_image: None,
        };
        assert_eq!(
            resolve_link_anchors(&page),
            vec![
                ("LinkedIn".to_string(), "https://l".to_string()),
                ("GitHub".to_string(), "https://g".to_string()),
                ("Credly".to_string(), "https://c".to_string()),
            ]
        );
    }

    /// A one-line code cell at `[l, r] × [t, b]` (top-left coords).
    fn cell(text: &str, l: f32, t: f32, r: f32, b: f32) -> TextCell {
        TextCell {
            text: text.into(),
            l,
            t,
            r,
            b,
        }
    }

    /// OCR-path grouping (docling's `_remove_overlapping_clusters("regular")`):
    /// the low-score paragraph box RT-DETR draws over its own high-score line
    /// boxes collapses to one region — the group's union, with the survivor's
    /// label and score — so region-scoped OCR reads each line once. Regions
    /// that merely sit near each other, and specials, are untouched.
    #[test]
    fn merge_overlapping_regulars_collapses_a_block_over_its_lines() {
        let mut regions = vec![
            region("text", 0.84, 60.0, 186.0, 270.0, 198.0),
            region("text", 0.80, 60.0, 160.0, 294.0, 172.0),
            region("text", 0.79, 59.0, 107.0, 272.0, 119.0),
            // The paragraph box, lower score, containing all three lines.
            region("text", 0.52, 59.0, 107.0, 295.0, 200.0),
            // Elsewhere on the page: stays as is.
            region("section_header", 0.77, 60.0, 71.0, 253.0, 86.0),
            // A picture the block overlaps is not a regular — never grouped.
            region("picture", 0.9, 50.0, 100.0, 300.0, 210.0),
        ];
        merge_overlapping_regulars(&mut regions);
        assert_eq!(regions.len(), 3, "{regions:?}");
        let block = regions
            .iter()
            .find(|r| r.label == "text")
            .expect("one text");
        // docling keeps the largest passing candidate unless a rival is both
        // comparable in size and > 0.05 more confident; the 16× larger block
        // passes, and a smaller line never replaces a larger current best.
        // Either way the survivor spans the whole group.
        assert_eq!(
            (block.l, block.t, block.r, block.b),
            (59.0, 107.0, 295.0, 200.0)
        );
        assert!(regions.iter().any(|r| r.label == "section_header"));
        assert!(regions.iter().any(|r| r.label == "picture"));
    }

    /// The pairwise rules, each in the arrangement where it decides the
    /// outcome: docling seeds the survivor with the group's first passing
    /// cluster and a later one replaces it only when larger *and* within
    /// 0.05 confidence, so a rule that merely lets a cluster pass matters
    /// exactly when that cluster comes first — a same-sized list item ahead
    /// of a far more confident text box, a code box ahead of the text it
    /// contains. Without the rule either would be rejected outright (similar
    /// size, rival > 0.05 more confident) and the text box would win.
    #[test]
    fn merge_overlapping_regulars_follows_the_preference_rules() {
        let mut regions = vec![
            region("list_item", 0.6, 0.0, 0.0, 102.0, 20.0),
            region("text", 0.9, 0.0, 0.0, 100.0, 20.0),
        ];
        merge_overlapping_regulars(&mut regions);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].label, "list_item");

        let mut regions = vec![
            region("code", 0.6, 0.0, 0.0, 100.0, 100.0),
            region("text", 0.9, 2.0, 2.0, 98.0, 98.0),
        ];
        merge_overlapping_regulars(&mut regions);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].label, "code");

        // No rule applies: a near-identical rival that is > 0.05 more
        // confident rejects the candidate whatever the order.
        for order in [[0.9, 0.6], [0.6, 0.9]] {
            let mut regions = vec![
                region("text", order[0], 0.0, 0.0, 100.0, 20.0),
                region("text", order[1], 0.0, 0.0, 105.0, 21.0),
            ];
            merge_overlapping_regulars(&mut regions);
            assert_eq!(regions.len(), 1);
            assert_eq!(regions[0].score, 0.9, "the confident twin wins");
            assert_eq!(
                (regions[0].r, regions[0].b),
                (105.0, 21.0),
                "on the union box"
            );
        }

        // Side by side (no containment, IoU 0): nothing to merge.
        let mut regions = vec![
            region("text", 0.9, 0.0, 0.0, 100.0, 20.0),
            region("text", 0.9, 0.0, 22.0, 100.0, 42.0),
        ];
        merge_overlapping_regulars(&mut regions);
        assert_eq!(regions.len(), 2);
    }

    #[test]
    fn footer_under_a_body_less_heading_is_its_text() {
        // The reporting CV's last page: `## Languages` at t=773.7..783.4 and
        // its one-line body at 798.5..808.7, labelled page_footer (A4, 595 pt).
        let mut regions = vec![
            region("list_item", 0.9, 66.0, 754.0, 353.0, 765.0),
            region("section_header", 0.94, 43.0, 773.7, 89.5, 783.4),
            region("page_footer", 0.88, 43.0, 798.5, 527.8, 808.7),
        ];
        reclaim_heading_body_footers(&mut regions, 595.28);
        assert_eq!(regions[2].label, "text");
        assert_eq!(regions[1].label, "section_header");

        // A heading with its own paragraph and a running footer below: kept.
        let mut regions = vec![
            region("section_header", 0.9, 43.0, 700.0, 120.0, 710.0),
            region("text", 0.9, 43.0, 714.0, 520.0, 780.0),
            region("page_footer", 0.9, 43.0, 798.0, 520.0, 808.0),
        ];
        reclaim_heading_body_footers(&mut regions, 595.28);
        assert_eq!(regions[2].label, "page_footer");

        // A page number under a trailing heading is too narrow to be a body.
        let mut regions = vec![
            region("section_header", 0.9, 43.0, 773.0, 120.0, 783.0),
            region("page_footer", 0.9, 280.0, 798.0, 300.0, 808.0),
        ];
        reclaim_heading_body_footers(&mut regions, 595.28);
        assert_eq!(regions[1].label, "page_footer");

        // Too far below the heading (a real footer after a heading that ends
        // the page): kept.
        let mut regions = vec![
            region("section_header", 0.9, 43.0, 700.0, 120.0, 710.0),
            region("page_footer", 0.9, 43.0, 798.0, 520.0, 808.0),
        ];
        reclaim_heading_body_footers(&mut regions, 595.28);
        assert_eq!(regions[1].label, "page_footer");
    }

    fn region(label: &'static str, score: f32, l: f32, t: f32, r: f32, b: f32) -> Region {
        Region {
            label,
            score,
            l,
            t,
            r,
            b,
        }
    }

    /// #1091: docling keeps a TOC region's `document_index` label on its
    /// `TableItem`, and a caption no graphic claims stays in the body as a
    /// `caption` item (upstream's `redp5110_sampled.json` /
    /// `2203.01017v2.json`), not `table` / `text`. The Markdown is unchanged.
    #[test]
    fn document_index_and_unpaired_caption_keep_their_labels() {
        let cells = vec![
            cell("Intro", 20.0, 20.0, 60.0, 28.0),
            cell("1", 160.0, 20.0, 170.0, 28.0),
            cell("Body text.", 20.0, 60.0, 100.0, 68.0),
            cell(
                "Figure 14: Example with multi-line text.",
                20.0,
                120.0,
                180.0,
                128.0,
            ),
        ];
        let regions = vec![
            region("document_index", 0.9, 18.0, 18.0, 182.0, 30.0),
            region("text", 0.9, 18.0, 58.0, 102.0, 70.0),
            region("caption", 0.9, 18.0, 118.0, 182.0, 130.0),
        ];
        let page = PdfPage::from_cells(200.0, 200.0, 2.0, cells);
        let n = regions.len();
        let (nodes, _) = super::assemble_page(&page, regions, &vec![None; n], &vec![None; n], None);
        let mut doc = docling_core::DoclingDocument::new("t");
        doc.set_nodes(nodes);
        let json = doc.export_to_json_value();
        assert_eq!(json["tables"][0]["label"], "document_index", "{json}");
        let caption = json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["text"] == "Figure 14: Example with multi-line text.")
            .expect("the caption item");
        assert_eq!(caption["label"], "caption", "{caption}");
        assert_eq!(caption["parent"]["$ref"], "#/body", "{caption}");
        let md = doc.export_to_markdown();
        assert!(
            md.ends_with("Body text.\n\nFigure 14: Example with multi-line text.\n"),
            "{md}"
        );
    }

    #[test]
    fn resolve_collapses_nested_code_keeping_the_larger_box() {
        // A tight high-score `code` box and a taller lower-score near-duplicate that
        // contains it must collapse to one — the *larger* box, so every cell stays
        // covered and nothing leaks out as orphan text.
        let tight = region("code", 0.95, 78.0, 292.0, 300.0, 330.0);
        let wide = region("code", 0.66, 63.0, 260.0, 320.0, 346.0);
        let kept = super::resolve(vec![tight, wide]);
        assert_eq!(kept.len(), 1, "nested code boxes must collapse to one");
        assert!(
            kept[0].l == 63.0 && kept[0].b == 346.0,
            "the larger containing box is kept"
        );
    }

    /// #1233, right_to_left_03's layout: a form around the fields, a form
    /// coinciding with the table below them, and a weaker form around both.
    /// docling elects the container bucket's survivor first — the large one,
    /// ≤ 0.2 less confident than the running best and > 2× its rivals' area
    /// — and only then drops a container coinciding with a table; `greedy`
    /// kept the confident field form and the table fell outside it.
    #[test]
    fn resolve_elects_the_container_before_the_cross_type_pass() {
        let kept = super::resolve(vec![
            region("form", 0.81, 64.0, 157.0, 526.0, 323.0),
            region("table", 0.71, 71.0, 366.0, 501.0, 598.0),
            region("form", 0.67, 71.0, 366.0, 501.0, 598.0),
            region("form", 0.61, 66.0, 153.0, 524.0, 597.0),
        ]);
        let forms: Vec<&Region> = kept.iter().filter(|r| r.label == "form").collect();
        assert_eq!(forms.len(), 1, "one container per overlapping group");
        assert_eq!((forms[0].t, forms[0].b), (153.0, 597.0), "the whole form");
        assert_eq!(kept.iter().filter(|r| r.label == "table").count(), 1);
    }

    /// #1233: a `form` / `key_value_region` is written as docling's
    /// `form_area` / `key_value_area` group (named `group`) holding the
    /// regions inside it, in reading order; text outside it and a page footer
    /// drawn inside its box stay outside the group; an empty container is an
    /// empty group.
    #[test]
    fn containers_are_written_as_groups_of_their_children() {
        let cells = vec![
            cell("Intro", 50.0, 50.0, 150.0, 60.0),
            cell("Name: Ann", 60.0, 110.0, 160.0, 120.0),
            cell("Date: today", 60.0, 140.0, 160.0, 150.0),
            cell("Page 1", 60.0, 280.0, 100.0, 290.0),
            cell("Outro", 50.0, 340.0, 150.0, 350.0),
        ];
        let page = PdfPage::from_cells(400.0, 400.0, 2.0, cells);
        let regions = vec![
            region("text", 0.9, 50.0, 50.0, 150.0, 60.0),
            region("key_value_region", 0.8, 55.0, 100.0, 300.0, 295.0),
            region("text", 0.9, 60.0, 110.0, 160.0, 120.0),
            region("text", 0.9, 60.0, 140.0, 160.0, 150.0),
            region("page_footer", 0.9, 60.0, 280.0, 100.0, 290.0),
            region("text", 0.9, 50.0, 340.0, 150.0, 350.0),
            region("form", 0.8, 200.0, 360.0, 300.0, 380.0),
        ];
        let n = regions.len();
        let (nodes, _) = super::assemble_page(&page, regions, &vec![None; n], &vec![None; n], None);
        let groups: Vec<(&str, Option<&str>, &Vec<Node>)> = nodes
            .iter()
            .filter_map(|n| match n {
                Node::Group {
                    label,
                    name,
                    children,
                    ..
                } => Some((label.as_str(), name.as_deref(), children)),
                _ => None,
            })
            .collect();
        assert_eq!(groups.len(), 2, "{nodes:#?}");
        let (label, name, children) = groups[0];
        assert_eq!((label, name), ("key_value_area", Some("group")));
        let inside = format!("{children:?}");
        assert_eq!(children.len(), 2, "{inside}");
        assert!(
            inside.find("Name: Ann") < inside.find("Date: today"),
            "{inside}"
        );
        for outside in ["Intro", "Page 1", "Outro"] {
            assert!(!inside.contains(outside), "{outside} is not a child");
        }
        assert_eq!((groups[1].0, groups[1].2.len()), ("form_area", 0));
    }

    #[test]
    fn resolve_keeps_distinct_and_differently_typed_regions() {
        // A text box fully inside a lower-score *table* must NOT be collapsed (the
        // code dedup is code-only), and two separate code blocks stay separate.
        let text = region("text", 0.95, 90.0, 210.0, 200.0, 230.0);
        let table = region("table", 0.60, 80.0, 200.0, 400.0, 500.0);
        assert_eq!(super::resolve(vec![text, table]).len(), 2);

        let code_a = region("code", 0.9, 78.0, 100.0, 300.0, 140.0);
        let code_b = region("code", 0.9, 78.0, 300.0, 300.0, 360.0); // far below, no overlap
        assert_eq!(super::resolve(vec![code_a, code_b]).len(), 2);
    }

    /// A two-column glossary page came out as three column
    /// tables *and* one low-score whole-page table over them. docling's wrapper
    /// `_remove_overlapping_clusters` keeps one table per overlapping group
    /// (here the whole-page one: > 2× every rival's area and ≤ 0.2 less
    /// confident than the running best); `greedy` alone kept all four and
    /// emitted every cell twice.
    #[test]
    fn resolve_keeps_one_table_per_nested_group() {
        let kept = super::resolve(vec![
            region("table", 0.71, 26.0, 203.0, 183.0, 558.0),
            region("table", 0.67, 26.0, 55.0, 183.0, 196.0),
            region("table", 0.66, 196.0, 56.0, 354.0, 561.0),
            region("table", 0.53, 25.0, 53.0, 354.0, 561.0),
        ]);
        assert_eq!(kept.len(), 1, "one survivor per overlapping group");
        assert_eq!((kept[0].l, kept[0].b), (25.0, 561.0));
        // Side-by-side tables that don't overlap stay separate.
        let kept = super::resolve(vec![
            region("table", 0.9, 26.0, 55.0, 183.0, 558.0),
            region("table", 0.9, 196.0, 56.0, 354.0, 561.0),
        ]);
        assert_eq!(kept.len(), 2);
    }

    /// A dense data table detected as both picture (0.80) and table (0.62) on one box.
    /// The picture is ≥ 0.1 more confident, so `_handle_cross_type_overlaps`
    /// keeps both, and the dense table text passed the text-panel gates: the
    /// demoted paragraph repeated every cell the table grid renders. A
    /// paragraph > 80 % inside a surviving table is the table's child and is
    /// not emitted; a panel with no table under it still demotes.
    #[test]
    fn text_panel_over_a_table_does_not_repeat_its_cells() {
        let lines = |t0: f32| -> Vec<TextCell> {
            (0..4)
                .map(|i| {
                    let t = t0 + 10.0 * i as f32;
                    cell("1 2 3 4 5 6 7 8 9 10 11 12", 5.0, t, 95.0, t + 8.0)
                })
                .collect()
        };
        let mut cells = lines(0.0);
        cells.extend(lines(200.0));
        let mut regions = vec![
            region("picture", 0.80, 0.0, 0.0, 100.0, 45.0),
            region("table", 0.62, 0.0, 0.0, 100.0, 45.0),
            region("picture", 0.80, 0.0, 200.0, 100.0, 245.0),
        ];
        super::recover_text_panels(&mut regions, &cells);
        assert_eq!(
            regions.iter().map(|r| r.label).collect::<Vec<_>>(),
            ["table", "text"]
        );
        assert_eq!(regions[1].t, 200.0, "the table-free panel still demotes");
    }

    /// docling's `ListItemMarkerProcessor` + docling-core's Markdown list rules
    /// (see `list_item_node`): a bullet glyph or `-` is split off and the
    /// serializer's own `-` printed (2305's OTSL list reads `- "C" cell`, not
    /// `- - "C" cell`); `N.` is an ordered item; any other marker with a letter
    /// or digit stays in the text behind the bullet; no marker → plain bullet.
    #[test]
    fn list_item_markers_split_like_docling() {
        // The marker as DocLang reads it: the overlay's, else the node's.
        let text_of = |n: &Node| match n {
            Node::ListItem {
                ordered,
                number,
                text,
                marker,
                dclx,
                ..
            } => (
                *ordered,
                *number,
                text.clone(),
                dclx.as_ref().map_or(marker.clone(), |d| d.marker.clone()),
            ),
            other => panic!("{other:?}"),
        };
        let loc = [0, 0, 100, 10];
        assert_eq!(
            text_of(&super::list_item_node(
                "- \"C\" cell - a new table cell",
                loc,
                false
            )),
            (
                false,
                0,
                "\"C\" cell - a new table cell".into(),
                Some("-".into())
            )
        );
        assert_eq!(
            text_of(&super::list_item_node("• Bullet text", loc, false)),
            (false, 0, "Bullet text".into(), Some("•".into()))
        );
        assert_eq!(
            text_of(&super::list_item_node("3. Third step", loc, false)),
            (true, 3, "Third step".into(), Some("3.".into()))
        );
        assert_eq!(
            text_of(&super::list_item_node("a) Option", loc, false)),
            (false, 0, "a) Option".into(), Some("a)".into()))
        );
        assert_eq!(
            text_of(&super::list_item_node("1.2 Nested outline", loc, false)),
            (false, 0, "1.2 Nested outline".into(), Some("1.2".into()))
        );
        // 2203's `3.a. If all IOU scores…`: a compound marker is not an item
        // number — docling prints `- 3.a. If all…`.
        assert_eq!(
            text_of(&super::list_item_node("3.a. If all IOU scores", loc, false)),
            (
                false,
                0,
                "3.a. If all IOU scores".into(),
                Some("3.a.".into())
            )
        );
        // A glued symbol-font bullet is stripped, a spaced one is the marker.
        assert_eq!(
            text_of(&super::list_item_node("•Glued", loc, false)),
            (false, 0, "Glued".into(), Some("·".into()))
        );
        // docling#5043's `test_private_use_font_bullets_are_markers`: the
        // Symbol/Wingdings bullets as private-use code points (a Word-exported
        // PDF's text layer) are bullet markers, never part of the item text.
        for bullet in ['\u{F0B7}', '\u{F0A7}', '\u{F0D8}'] {
            let input = format!("{bullet} Transcribo: converts audio to text");
            assert_eq!(
                text_of(&super::list_item_node(&input, loc, false)),
                (
                    false,
                    0,
                    "Transcribo: converts audio to text".into(),
                    Some(bullet.to_string())
                )
            );
            assert_eq!(super::split_list_marker(&input).map(|m| m.2), Some(false));
            assert_eq!(super::checkbox_glyph(bullet), None);
        }
        for bullet in super::PUA_FONT_BULLETS {
            assert!(super::LIST_BULLET_MARKERS.contains(bullet), "{bullet:?}");
            // Glued to the text it is stripped like `•Glued`.
            assert_eq!(
                text_of(&super::list_item_node(
                    &format!("{bullet}Glued"),
                    loc,
                    false
                )),
                (false, 0, "Glued".into(), Some("·".into()))
            );
        }
        // No whitespace after the glyph → not a marker (docling's `\s` is required).
        assert_eq!(
            text_of(&super::list_item_node("-5 degrees", loc, false)),
            (false, 0, "-5 degrees".into(), Some("·".into()))
        );
        // The remaining numbered shapes, first-wins like docling's list.
        for (input, marker, body) in [
            ("1.2.3. Deep", "1.2.3.", "Deep"),
            ("9a) Nine-a", "9a)", "Nine-a"),
            ("(3.a) Paren", "(3.a)", "Paren"),
            ("12) Twelve", "12)", "Twelve"),
            ("(4) Four", "(4)", "Four"),
            ("[7] Seven", "[7]", "Seven"),
            ("iv. Roman", "iv.", "Roman"),
            ("IX. Roman", "IX.", "Roman"),
            ("b. Letter", "b.", "Letter"),
            ("B) Letter", "B)", "Letter"),
        ] {
            assert_eq!(
                super::split_list_marker(input),
                Some((marker, body, true)),
                "{input}"
            );
        }
        // A `1.2.` whose optional dot would eat the separator backtracks like
        // Python's regex; a marker with nothing after the whitespace is none.
        assert_eq!(
            super::split_list_marker("1.2.\tx"),
            Some(("1.2.", "x", true))
        );
        assert_eq!(super::split_list_marker("1. "), None);
        assert_eq!(super::split_list_marker("• "), None);
        assert_eq!(
            text_of(&super::list_item_node("Plain item", loc, false)),
            (false, 0, "Plain item".into(), Some("·".into()))
        );
    }

    /// A `case_auto` marker is printed once: it rides in the item's text, so
    /// the Markdown serializer — which applies docling-core's AUTO rule to a
    /// marker it is handed — must not be handed it too (`- (1) (1) text`, the
    /// four drifted PDF snapshots of the docling 2.142 serializer change).
    /// The bullet glyph and `N.` shapes keep their Markdown marker.
    #[test]
    fn case_auto_marker_prints_once_in_markdown() {
        let loc = [0, 0, 100, 10];
        let nodes: Vec<Node> = [
            "(1) Human annotation",
            "[21] Peng Zhang",
            "a) Option",
            "• Bullet",
            "3. Third",
        ]
        .iter()
        .enumerate()
        .map(|(i, t)| super::list_item_node(t, loc, i == 0))
        .collect();
        for n in &nodes[..3] {
            let Node::ListItem { marker, dclx, .. } = n else {
                unreachable!()
            };
            assert_eq!(marker, &None, "{n:?}");
            assert!(dclx.as_ref().is_some_and(|d| d.marker.is_some()), "{n:?}");
        }
        let mut doc = docling_core::DoclingDocument::new("t");
        doc.set_nodes(nodes);
        let md = doc.export_to_markdown();
        for line in [
            "- (1) Human annotation",
            "- [21] Peng Zhang",
            "- a) Option",
            "- Bullet",
            "3. Third",
        ] {
            assert!(md.lines().any(|l| l == line), "missing {line:?} in:\n{md}");
        }
        assert!(!md.contains("(1) (1)") && !md.contains("[21] [21]"), "{md}");
    }

    /// The JSON carries a PDF list item as docling's `ListItemMarkerProcessor`
    /// leaves it, whatever the Markdown spelling: `orig` with the marker,
    /// `text` without it, the marker itself, and `enumerated` for a numbered
    /// marker of any shape (#1111: `[21]` was written as a `-` bullet whose
    /// text held it, and an `N.` or bullet item lost the marker from `orig`).
    /// An item that matches no marker has an empty one.
    #[test]
    fn json_list_items_carry_the_marker_split() {
        let loc = [0, 0, 100, 10];
        let mut doc = docling_core::DoclingDocument::new("t");
        doc.set_nodes(
            [
                "[21] Peng Zhang",
                "a) Option",
                "3. Third",
                "· Bullet",
                "Plain <item>",
                "•Glued",
            ]
            .iter()
            .enumerate()
            .map(|(i, t)| super::list_item_node(t, loc, i == 0))
            .collect(),
        );
        let json = doc.export_to_json_value();
        let got: Vec<(&str, &str, &str, bool)> = json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["orig"].as_str().unwrap(),
                    t["text"].as_str().unwrap(),
                    t["marker"].as_str().unwrap(),
                    t["enumerated"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("[21] Peng Zhang", "Peng Zhang", "[21]", true),
                ("a) Option", "Option", "a)", true),
                ("3. Third", "Third", "3.", true),
                ("· Bullet", "Bullet", "·", false),
                ("Plain <item>", "Plain <item>", "", false),
                ("Glued", "Glued", "", false),
            ]
        );
        // The Markdown is what it was.
        let md = doc.export_to_markdown();
        for line in ["- [21] Peng Zhang", "- a) Option", "3. Third", "- Bullet"] {
            assert!(md.lines().any(|l| l == line), "missing {line:?} in:\n{md}");
        }
    }

    #[test]
    fn code_language_label_above_code_is_detected() {
        // A bare "XML" token directly above a code box is a language label; a real
        // heading above the same code is not; a language word with no code below is
        // left alone.
        let label = region("section_header", 0.9, 76.0, 540.0, 96.0, 549.0);
        let code = region("code", 0.7, 77.0, 552.0, 290.0, 640.0);
        let heading = region("section_header", 0.9, 76.0, 500.0, 260.0, 512.0);
        let cells = vec![
            cell("XML", 78.0, 541.0, 94.0, 548.0),       // inside `label`
            cell("Overview", 78.0, 501.0, 250.0, 511.0), // inside `heading`
        ];
        let drop = super::code_language_labels(&[label, code, heading], &cells);
        assert_eq!(drop, vec![true, false, false], "only the label is consumed");

        // Same label with no code region present → not consumed.
        let label2 = region("section_header", 0.9, 76.0, 540.0, 96.0, 549.0);
        let only = vec![cell("XML", 78.0, 541.0, 94.0, 548.0)];
        assert_eq!(super::code_language_labels(&[label2], &only), vec![false]);

        // A label swallowed into the top of a wider code box (negative gap) is still
        // recognized.
        let inside_lbl = region("text", 0.9, 76.0, 540.0, 96.0, 549.0);
        let wide_code = region("code", 0.7, 63.0, 531.0, 320.0, 654.0);
        let cells2 = vec![cell("XML", 78.0, 541.0, 94.0, 548.0)];
        assert_eq!(
            super::code_language_labels(&[inside_lbl, wide_code], &cells2),
            vec![true, false]
        );

        assert!(super::is_code_language("XML") && super::is_code_language("c#"));
        assert!(!super::is_code_language("Configure") && !super::is_code_language("XML schema"));
    }

    #[test]
    fn code_region_text_keeps_lines_and_indentation() {
        // Three source lines; each glyph is 6 units wide (width / chars = 6), so the
        // `int X;` line indented to x=22 is (22-10)/6 = 2 spaces in.
        let region = Region {
            label: "code",
            score: 1.0,
            l: 0.0,
            t: -5.0,
            r: 100.0,
            b: 40.0,
        };
        let cells = vec![
            cell("struct P {", 10.0, 0.0, 70.0, 10.0),
            cell("int X;", 22.0, 12.0, 58.0, 22.0),
            cell("}", 10.0, 24.0, 16.0, 34.0),
        ];
        assert_eq!(code_region_text(&region, &cells), "struct P {\n  int X;\n}");
    }

    #[test]
    fn code_region_text_tightens_punctuation_without_eating_indentation() {
        // A fluent `.Foo()` line at x=22 (2 chars in). Per-line tightening must not
        // consume the leading indent space by matching " ." across it.
        let region = Region {
            label: "code",
            score: 1.0,
            l: 0.0,
            t: -5.0,
            r: 100.0,
            b: 40.0,
        };
        let cells = vec![
            cell("builder", 10.0, 0.0, 52.0, 10.0),
            // pdfium spaced the call: ".Foo (x)" tightens to ".Foo(x)", still 2-indented.
            cell(".Foo (x)", 22.0, 12.0, 70.0, 22.0),
        ];
        assert_eq!(code_region_text(&region, &cells), "builder\n  .Foo(x)");
    }

    #[test]
    fn code_region_text_orders_out_of_order_cells_and_ignores_blank_lines() {
        let region = Region {
            label: "code",
            score: 1.0,
            l: 0.0,
            t: -5.0,
            r: 100.0,
            b: 60.0,
        };
        // Fed bottom-up and with a whitespace-only cell; output is top-down, no blank.
        let cells = vec![
            cell("b();", 10.0, 24.0, 34.0, 34.0),
            cell("   ", 10.0, 12.0, 20.0, 22.0),
            cell("a();", 10.0, 0.0, 34.0, 10.0),
        ];
        assert_eq!(code_region_text(&region, &cells), "a();\nb();");
        // No code cells → empty, so the caller falls back to the prose text.
        assert_eq!(code_region_text(&region, &[]), "");
    }

    fn para(text: &str) -> Node {
        Node::Paragraph { text: text.into() }
    }

    /// Run a node sequence through [`StreamAssembler`] with the given page splits
    /// and assert the flushed result equals one-shot [`merge_continuations`].
    fn assert_stream_eq(nodes: &[Node], splits: &[usize]) {
        assert_stream_eq_under(nodes, splits, Continuations::Lines);
    }

    fn assert_stream_eq_under(nodes: &[Node], splits: &[usize], how: Continuations) {
        let mut want = nodes.to_vec();
        merge_continuations(&mut want, how);

        let mut asm = StreamAssembler::new(how);
        let mut got = Vec::new();
        let mut start = 0;
        for &end in splits {
            got.extend(asm.push(nodes[start..end].to_vec()));
            start = end;
        }
        got.extend(asm.push(nodes[start..].to_vec()));
        got.extend(asm.finish());
        assert_eq!(got, want, "stream assembly diverged (splits={splits:?})");
    }

    #[test]
    fn running_head_floats_to_page_front() {
        let cells = vec![
            cell("HEAD — 7", 350.0, 40.0, 500.0, 50.0),
            cell("marker", 70.0, 70.0, 90.0, 80.0),
            cell("body", 100.0, 90.0, 300.0, 100.0),
        ];
        let mut nodes = vec![
            Node::PageInfo {
                page_no: 1,
                width: 600.0,
                height: 800.0,
            },
            para("marker"),
            para("body"),
            para("HEAD — 7"),
        ];
        float_running_head(&mut nodes, &cells);
        assert_eq!(nodes[1], para("HEAD — 7"));
        assert_eq!(nodes[3], para("body"));
    }

    #[test]
    fn stream_assembler_matches_merge_continuations() {
        // Open fragment + lowercase continuation split across a page boundary.
        let cross = [para("the definition of"), para("lists in scope")];
        assert_stream_eq(&cross, &[1]);
        assert_stream_eq(&cross, &[]);

        // Continuation that wraps around a figure (+ its caption) on the boundary.
        let wrap = [
            para("the wing type that is"),
            Node::Picture {
                caption: None,
                caption_href: None,
                image: None,
                classification: None,
                description: None,
                caption_parent: Default::default(),
                caption_location: None,
            },
            para("Fig. 1. a diagram"),
            para("the most common kind"),
        ];
        for splits in [&[][..], &[1][..], &[2][..], &[3][..], &[1, 3][..]] {
            assert_stream_eq(&wrap, splits);
        }

        // A heading between fragments blocks the merge (must still flush correctly).
        let blocked = [
            para("ends mid word and"),
            Node::Heading {
                level: 2,
                text: "New Section".into(),
            },
            para("more body here"),
        ];
        for splits in [&[][..], &[1][..], &[2][..]] {
            assert_stream_eq(&blocked, splits);
        }

        // A chain across three pages: each page is one open lowercase fragment.
        let chain = [
            para("alpha beta"),
            para("gamma delta"),
            para("epsilon zeta"),
        ];
        assert_stream_eq(&chain, &[1, 2]);
    }

    /// On laid-out pages docling joins two text items only across a page
    /// break (or into the next column, which `predict_merges` does per
    /// page): two paragraphs down one column stay two. A chain that crossed
    /// a break goes on down the new page, since upstream tests the head's
    /// page.
    #[test]
    fn laid_out_paragraphs_merge_only_across_a_page_break() {
        let merged = |nodes: &[Node]| {
            let mut nodes = nodes.to_vec();
            merge_continuations(&mut nodes, Continuations::AcrossPages);
            nodes
        };
        let one_page = [page(1), para("the definition of"), para("lists in scope")];
        assert_eq!(merged(&one_page), one_page);
        let two_pages = [
            page(1),
            para("the definition of"),
            page(2),
            para("lists in scope, as"),
            para("given above"),
        ];
        assert_eq!(
            merged(&two_pages),
            [
                page(1),
                para("the definition of lists in scope, as given above"),
                page(2),
            ]
        );
        // Streamed a page at a time, the same.
        assert_stream_eq_under(&one_page, &[], Continuations::AcrossPages);
        assert_stream_eq_under(&two_pages, &[2], Continuations::AcrossPages);
        // The text-layer paths build their paragraphs from lines this way.
        let mut lines = one_page.to_vec();
        merge_continuations(&mut lines, Continuations::Lines);
        assert_eq!(lines, [page(1), para("the definition of lists in scope")]);
    }

    /// docling#4387 (`test_readingorder_hyphenated_merges.py`): a paragraph
    /// merge keeps a hyphen that belongs to the word — after a one-character
    /// token, or before a digit — and joins without a space; a wrapped word
    /// still fuses, a soft hyphen always does, and the #920 elliptical
    /// compound before a conjunction keeps its space.
    #[test]
    fn paragraph_merge_keeps_a_hyphen_that_belongs_to_the_word() {
        let merged = |a: &str, b: &str| {
            let mut nodes = vec![para(a), para(b)];
            merge_continuations(&mut nodes, Continuations::Lines);
            nodes
        };
        assert_eq!(merged("algo-", "rithms"), [para("algorithms")]);
        assert_eq!(merged("algo\u{ad}", "rithms"), [para("algorithms")]);
        assert_eq!(
            merged("undecanal or n-", "tridecanal"),
            [para("undecanal or n-tridecanal")]
        );
        assert_eq!(
            merged("Warte-", "und Behaltefristen"),
            [para("Warte- und Behaltefristen")]
        );
        assert_eq!(merged("A-", "und B-Seite"), [para("A- und B-Seite")]);
        // The digit case, at the join itself (our merge gate only takes a
        // lowercase continuation, as before).
        assert!(super::hyphen_belongs_to_word("6-methyl-", "5-hepten-2-one"));
        assert!(!super::hyphen_belongs_to_word("cost is -", "5.00 USD"));
        assert!(!super::hyphen_belongs_to_word("algo-", "rithms"));
        // docling#5498: an uppercase abbreviation, lowercase continuation.
        assert!(super::hyphen_belongs_to_word("the DNA-", "binding domain"));
        assert!(super::hyphen_belongs_to_word("E\u{d8}S-", "rettslige"));
        assert!(!super::hyphen_belongs_to_word("INFOR-", "MATION"));
    }

    /// #1127: a paragraph joined across page breaks keeps every fragment's
    /// box — docling's merged item has one `prov` per page, each with its
    /// `charspan` into the joined text — and the Markdown is unchanged.
    #[test]
    fn cross_page_merge_keeps_each_fragments_prov() {
        let loc = |y: u16, text: &str| super::located([50, y, 450, y + 40], para(text));
        let nodes = vec![
            page(6),
            loc(400, "As noted in Table 1, a self-attention"),
            // A figure and its caption at the foot of page 6, looked past.
            icon(10),
            para("Figure 2: a diagram"),
            page(7),
            loc(20, "layer connects all positions and a separ-"),
            page(8),
            loc(30, "able convolution comes last."),
            loc(100, "A new paragraph."),
        ];
        let mut merged = nodes.clone();
        merge_continuations(&mut merged, Continuations::AcrossPages);
        let text = "As noted in Table 1, a self-attention layer connects all \
                    positions and a separable convolution comes last.";
        assert_eq!(merged[1], loc(400, text));
        // The markers stand right after the paragraph, in page order.
        let head = "As noted in Table 1, a self-attention".chars().count();
        // `separ-` + `able`: the split word joins without a space.
        let stem = "As noted in Table 1, a self-attention layer connects all positions and a separ"
            .chars()
            .count();
        let total = text.chars().count();
        assert_eq!(
            merged[2],
            Node::ProvContinuation {
                location: [50, 20, 450, 60],
                prev_end: head,
                span: [head + 1, stem],
                page_skip: 1,
                exact: None,
            }
        );
        assert_eq!(
            merged[3],
            Node::ProvContinuation {
                location: [50, 30, 450, 70],
                prev_end: stem,
                span: [stem, total],
                page_skip: 2,
                exact: None,
            }
        );
        // Streamed a page at a time, the same.
        assert_stream_eq_under(&nodes, &[4, 6], Continuations::AcrossPages);
        assert_stream_eq_under(&nodes, &[5], Continuations::AcrossPages);

        let mut doc = docling_core::DoclingDocument::new("t");
        doc.set_nodes(merged.clone());
        let json = doc.export_to_json_value();
        let item = &json["texts"][0];
        assert_eq!(item["text"], text);
        let prov = item["prov"].as_array().expect("prov");
        let pages: Vec<_> = prov.iter().map(|p| p["page_no"].clone()).collect();
        assert_eq!(pages, [6, 7, 8]);
        let spans: Vec<[u64; 2]> = prov
            .iter()
            .map(|p| [0, 1].map(|k| p["charspan"][k].as_u64().unwrap()))
            .collect();
        let as_u64 = |v: usize| v as u64;
        assert_eq!(
            spans,
            [
                [0, as_u64(head)],
                [as_u64(head) + 1, as_u64(stem)],
                [as_u64(stem), as_u64(total)]
            ]
        );
        // The continuation's box is on its own page: y 20..60 of 512 on an
        // 800 pt page, BOTTOMLEFT.
        assert_eq!(prov[1]["bbox"]["t"], 800.0 - 20.0 * 800.0 / 512.0);
        assert_eq!(prov[1]["bbox"]["b"], 800.0 - 60.0 * 800.0 / 512.0);
        // The next paragraph keeps its single prov on page 8.
        let next = json["texts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["text"] == "A new paragraph.")
            .unwrap();
        assert_eq!(next["prov"].as_array().unwrap().len(), 1);
        assert_eq!(next["prov"][0]["page_no"], 8);

        // The Markdown reads the markers as nothing; DocLang writes the
        // paragraph as a thread of its three boxes (#1207).
        let mut plain = docling_core::DoclingDocument::new("t");
        plain.set_nodes(
            merged
                .into_iter()
                .filter(|n| !matches!(n, Node::ProvContinuation { .. }))
                .collect(),
        );
        assert_eq!(doc.export_to_markdown(), plain.export_to_markdown());
        let doclang = doc.export_to_doclang();
        assert_eq!(doclang.matches("<thread thread_id=\"1\"/>").count(), 3);
        assert!(!doclang.contains("thread_id=\"2\""));
    }

    fn item(text: &str) -> Node {
        Node::ListItem {
            ordered: false,
            number: 0,
            first_in_list: false,
            text: text.into(),
            level: 0,
            marker: None,
            location: None,
            split: None,
            anchors: Vec::new(),
            dclx: None,
            href: None,
            layer: None,
        }
    }

    fn icon(x: u16) -> Node {
        super::located(
            [x, 0, x + 10, 10],
            Node::Picture {
                caption: None,
                caption_href: None,
                image: None,
                classification: None,
                description: None,
                caption_parent: Default::default(),
                caption_location: None,
            },
        )
    }

    fn page(no: usize) -> Node {
        Node::PageInfo {
            page_no: no,
            width: 600.0,
            height: 800.0,
        }
    }

    /// docling keeps a list open past a picture, table or code block: the
    /// icon beside a procedure's second step reads after the procedure, which
    /// stays one list; a paragraph closes the list and puts the icon down.
    /// Without an open list nothing moves.
    #[test]
    fn a_list_continues_past_a_picture_as_in_docling() {
        let heading = || Node::Heading {
            level: 2,
            text: "Cleaning".into(),
        };
        let mut nodes = vec![
            page(1),
            heading(),
            item("Unplug the appliance."),
            icon(1),
            item("Wipe the base."),
            item("Dry it."),
            para("Then plug it in again."),
            icon(2),
            item("Store it."),
            icon(3),
        ];
        let flags = vec![false; nodes.len()];
        super::continue_lists_past_asides(&mut nodes, &flags);
        assert_eq!(
            nodes,
            vec![
                page(1),
                heading(),
                item("Unplug the appliance."),
                item("Wipe the base."),
                item("Dry it."),
                icon(1),
                para("Then plug it in again."),
                icon(2),
                item("Store it."),
                icon(3),
            ]
        );
    }

    /// In a form area docling splits a list on any other element: a picture
    /// or table between two of the area's items stays between them.
    #[test]
    fn a_form_area_list_stops_at_a_table() {
        let mut nodes = vec![page(1), item("22 | first"), icon(1), item("23 | second")];
        let want = nodes.clone();
        super::continue_lists_past_asides(&mut nodes, &[false, true, true, true]);
        assert_eq!(nodes, want);
    }

    #[test]
    fn clean_text_dehyphenates_and_normalizes_typography() {
        // U+0002 line-wrap hyphen + the join space → merged word (like docling).
        assert_eq!(clean_text("com\u{2} pact"), "compact");
        assert_eq!(clean_text("end-to\u{2} end deep"), "end-toend deep");
        // A stray wrap hyphen (no following join) is dropped.
        assert_eq!(clean_text("word\u{2}"), "word");
        // Typographic punctuation → ASCII (docling-parse's sanitizer table):
        // single curly quotes become `'`, double ones `"` (docling-parse#349).
        assert_eq!(
            clean_text("Graph\u{2019}s \u{201c}x\u{201d} \u{201e}y\u{201c}"),
            "Graph's \"x\" \"y\""
        );
        assert_eq!(clean_text("a\u{2026}"), "a...");
        // The docling-parse sanitizer's internal spacing is preserved as
        // placed; line breaks/tabs normalize to a space, ends trim.
        assert_eq!(clean_text("a   b\nc"), "a   b c");
    }

    /// docling#4064: a form's children are emitted together where the form
    /// sits in the top-level order, not interleaved with surrounding text.
    #[test]
    fn form_children_stay_together_in_reading_order() {
        let reg = |label: &'static str, l: f32, t: f32, r: f32, b: f32| Region {
            label,
            score: 0.9,
            l,
            t,
            r,
            b,
        };
        // Page: intro text, then a form spanning the left column with two
        // fields and a table inside, while a right-column paragraph sits
        // level with the form's first field (it would otherwise be read
        // between the form's children).
        let mut items = vec![
            reg("text", 50.0, 50.0, 550.0, 70.0),    // 0 intro
            reg("form", 50.0, 100.0, 300.0, 400.0),  // 1 container
            reg("text", 60.0, 110.0, 290.0, 130.0),  // 2 field A (child)
            reg("text", 320.0, 110.0, 550.0, 130.0), // 3 right column paragraph
            reg("table", 60.0, 150.0, 290.0, 300.0), // 4 table (child)
            reg("text", 60.0, 320.0, 290.0, 340.0),  // 5 field B (child)
            reg("text", 50.0, 450.0, 550.0, 470.0),  // 6 outro
        ];
        let cids = super::cluster_cids(&items, &[]);
        super::order_with_containers(&mut items, &cids, 600.0, 800.0, &[], |r| r);
        let order: Vec<(&str, f32)> = items.iter().map(|r| (r.label, r.t)).collect();
        // The form block (container, then its children top-down) is one unit.
        let form_pos = order.iter().position(|(l, _)| *l == "form").unwrap();
        assert_eq!(
            &order[form_pos..form_pos + 4],
            &[
                ("form", 100.0),
                ("text", 110.0),
                ("table", 150.0),
                ("text", 320.0)
            ]
        );
        assert_eq!(order[0], ("text", 50.0));
        assert_eq!(order[order.len() - 1], ("text", 450.0));
        // Without a container the plain order interleaves by geometry.
        let mut flat: Vec<Region> = items
            .iter()
            .filter(|r| r.label != "form")
            .cloned()
            .collect();
        let cids = super::cluster_cids(&flat, &[]);
        super::order_regions(&mut flat, &cids, 600.0, 800.0, &[], |r| r);
        assert_ne!(
            flat.iter().map(|r| r.t).collect::<Vec<_>>(),
            order
                .iter()
                .filter(|(l, _)| *l != "form")
                .map(|(_, t)| *t)
                .collect::<Vec<_>>()
        );
    }

    /// docling#3906: a picture inside a table lands in the covering cell,
    /// chosen by the picture's inferred grid position when cell boxes overlap.
    #[test]
    fn picture_matches_the_cell_at_its_grid_position() {
        let cell = |r: usize, c: usize, bbox: [f32; 4]| docling_core::TableCell {
            text: format!("r{r}c{c}"),
            bbox: Some(bbox),
            start_row: r,
            start_col: c,
            row_span: 1,
            col_span: 1,
            column_header: false,
            row_header: false,
            row_section: false,
        };
        // 2×2 grid; the (1,0) cell box is generous and also covers the picture.
        let cells = vec![
            cell(0, 0, [0.0, 0.0, 100.0, 50.0]),
            cell(0, 1, [100.0, 0.0, 200.0, 50.0]),
            cell(1, 0, [0.0, 50.0, 100.0, 100.0]),
            cell(1, 1, [100.0, 50.0, 200.0, 100.0]),
        ];
        let pic = Region {
            label: "picture",
            score: 0.9,
            l: 110.0,
            t: 60.0,
            r: 190.0,
            b: 95.0,
        };
        assert_eq!(super::match_picture_to_cell(&pic, &cells), Some((1.0, 3)));
        // A picture only half inside any cell is not nested.
        let straddling = Region {
            label: "picture",
            score: 0.9,
            l: 60.0,
            t: 60.0,
            r: 160.0,
            b: 95.0,
        };
        assert_eq!(super::match_picture_to_cell(&straddling, &cells), None);
    }

    /// docling#4052 (2.122): a line-final dash fuses the wrapped word only
    /// when attached to it; a detached dash is a literal and the lines join
    /// with a space.
    #[test]
    fn line_final_hyphen_fuses_only_when_attached_to_a_word() {
        let line = |text: &str, t: f32| TextCell {
            text: text.to_string(),
            l: 0.0,
            t,
            r: 100.0,
            b: t + 10.0,
        };
        // `algo-` / `rithms`: attached hyphen, alnum on both sides → fused.
        assert_eq!(
            cells_text(vec![&line("algo-", 0.0), &line("rithms", 12.0)]),
            "algorithms"
        );
        // docling#4387: a hyphen no hyphenation rule could have placed stays,
        // with no space — before a continuation opening on a digit …
        assert_eq!(
            cells_text(vec![&line("pp. 545-", 0.0), &line("561", 12.0)]),
            "pp. 545-561"
        );
        for (a, b, want) in [
            ("6-methyl-", "5-hepten-2-one", "6-methyl-5-hepten-2-one"),
            ("COVID-", "19 cases", "COVID-19 cases"),
            // … or after a one-character token.
            (
                "undecanal or n-",
                "tridecanal, from each blend",
                "undecanal or n-tridecanal, from each blend",
            ),
            ("i-", "butyric acid", "i-butyric acid"),
            // An underscore-bearing token is no split word (unchanged).
            ("foo_bar-", "baz", "foo_bar-baz"),
            // docling#5498: an uppercase abbreviation before a lowercase
            // continuation keeps its hyphen …
            ("the DNA-", "binding domain", "the DNA-binding domain"),
            ("E\u{d8}S-", "rettslige", "E\u{d8}S-rettslige"),
            // … an uppercase continuation is a hyphenated word.
            ("INFOR-", "MATION", "INFORMATION"),
        ] {
            assert_eq!(cells_text(vec![&line(a, 0.0), &line(b, 12.0)]), want);
        }
        // A dash after whitespace — a separator or a lone `-` cell — is kept and
        // the lines take the ordinary joining space.
        assert_eq!(
            cells_text(vec![&line("range -", 0.0), &line("wide", 12.0)]),
            "range - wide"
        );
        assert_eq!(
            cells_text(vec![&line("-", 0.0), &line("item", 12.0)]),
            "- item"
        );
        // Attached but the next line opens with no word (`x-` / `...`): dash
        // kept and, as before, no separating space.
        assert_eq!(
            cells_text(vec![&line("x-", 0.0), &line("...", 12.0)]),
            "x-..."
        );
    }

    #[test]
    fn lam_alef_only_swaps_a_genuinely_reversed_ligature() {
        // A mid-word `alef-variant + lam` is pdfium's reversed lam-alef ligature and
        // is swapped back to logical `lam + alef-variant` (`ب أ ل` → `ب ل أ`).
        assert_eq!(
            clean_text("\u{0628}\u{0623}\u{0644}"),
            "\u{0628}\u{0644}\u{0623}"
        );
        // But when the alef-variant is *already* preceded by a lam it is the logical
        // ligature `لآ`; the following lam is the next syllable's letter and must not
        // move. `التعلم الآلي` must stay `الآلي`, not become `اللآي`.
        assert_eq!(
            clean_text("\u{0627}\u{0644}\u{0622}\u{0644}\u{064a}"),
            "\u{0627}\u{0644}\u{0622}\u{0644}\u{064a}"
        );
    }

    /// The #419 page, in points: three layout boxes over one paragraph, two of
    /// them ending partway through a line. The sliced lines miss the 0.2 claim
    /// and become orphans; the third model box starts above the second orphan,
    /// so unfitted the reading order emits that box first and strands the line.
    fn sliced_paragraph() -> (Vec<Region>, Vec<TextCell>) {
        let line = |text: &str, t: f32, r: f32| cell(text, 60.0, t, r, t + 11.0);
        let cells = vec![
            line("The mission of this series is to improve", 135.0, 458.0),
            line("The books in this series are technical,", 147.0, 458.0),
            line("substantial. The authors are", 159.0, 458.0),
            line("highly experienced craftsmen and", 171.5, 458.0), // sliced: 1.5/11 under box A
            line("actually works in practice, as opposed", 185.0, 458.0),
            line("about what the author has done, not", 197.0, 458.0),
            line("about programming, there will be lots", 210.5, 458.0), // sliced: 1.5/11 under box B
            line("will be lots of case studies from real", 223.0, 206.0), // C's line
        ];
        let regions = vec![
            region("text", 0.9, 60.0, 132.0, 458.0, 173.0), // A: three lines + a sliver of the 4th
            region("text", 0.9, 60.0, 184.0, 458.0, 212.0), // B: two lines + a sliver of the 7th
            region("text", 0.9, 60.0, 216.0, 206.0, 227.0), // C: last line, box opening 5.5pt too early
        ];
        (regions, cells)
    }

    fn ordered_texts(regions: &[Region], cells: &[TextCell]) -> Vec<String> {
        let mut items: Vec<Region> = regions.to_vec();
        let cids = super::cluster_cids(&items, cells);
        super::order_regions(&mut items, &cids, 500.0, 700.0, &[], |r| r);
        super::region_texts_exclusive(&items, cells)
            .into_iter()
            .map(|t| t.chars().take(9).collect())
            .collect()
    }

    /// #1414: three paragraphs, each with its own box, and a weaker box
    /// around all of them. The paragraph boxes end a hair short of their
    /// text — line 2 reaches 0.1 pt past the first one's right edge, the last
    /// lines' descenders 2.5 pt past the bottoms — so the box over the stack
    /// held exactly those lines best and read them as a fourth paragraph,
    /// after the ones they were cut out of. They go back; the weak box goes.
    #[test]
    fn a_box_over_whole_paragraphs_does_not_take_their_edge_lines() {
        // Liberation Sans 11 pt on a 15 pt leading: ascent 9.96, descent 2.33.
        let line = |text: &str, r: f32, base: f32| cell(text, 72.0, base - 9.96, r, base + 2.33);
        let cells = vec![
            line("The garden club meets every Saturday morning beside the old pump house.", 442.6, 100.0),
            line("Visitors are welcome to walk around the beds and ask questions. Each spring the", 467.6, 115.0),
            line("members share seeds, tools and a long list of small jobs. Most of the work is", 443.1, 130.0),
            line("finished before lunch, and the rest can wait.", 284.2, 145.0),
            line("Rainwater runs from the shed roof into three blue barrels. On dry days the barrels", 468.2, 173.0),
            line("are emptied before noon and filled again from the well. A notebook in the shed", 453.0, 188.0),
            line("records what was planted and when it was picked.", 316.6, 203.0),
            line("Apples ripen in early autumn and are pressed into juice on the lawn. The empty", 457.8, 231.0),
            line("bottles are washed, dried and stored for the next year.", 335.5, 246.0),
        ];
        // The fp32 detections of the issue's page.
        let detections = || {
            vec![
                region("text", 0.81, 71.48, 88.11, 467.49, 144.71),
                region("text", 0.79, 71.42, 161.08, 468.27, 202.86),
                region("text", 0.76, 71.32, 219.26, 457.90, 245.78),
                region("text", 0.63, 71.40, 88.11, 468.97, 245.70),
            ]
        };
        let mut regions = detections();
        super::fit_regions_to_cells(&mut regions, &cells);
        let cids = super::cluster_cids(&regions, &cells);
        super::order_regions(&mut regions, &cids, 595.32, 841.92, &[], |r| r);
        assert_eq!(
            super::region_texts_exclusive(&regions, &cells),
            [
                "The garden club meets every Saturday morning beside the old pump house. \
                 Visitors are welcome to walk around the beds and ask questions. Each spring the \
                 members share seeds, tools and a long list of small jobs. Most of the work is \
                 finished before lunch, and the rest can wait.",
                "Rainwater runs from the shed roof into three blue barrels. On dry days the barrels \
                 are emptied before noon and filled again from the well. A notebook in the shed \
                 records what was planted and when it was picked.",
                "Apples ripen in early autumn and are pressed into juice on the lawn. The empty \
                 bottles are washed, dried and stored for the next year.",
            ]
        );

        // A block the model also proposed line by line, the line boxes too
        // short to win a cell (`normal_4pages` p. 1, docling-exact): the
        // block keeps every line — a box that owns nothing takes none back.
        let cells = vec![
            cell("Published 2 April 2020", 61.5, 109.0, 151.0, 120.5),
            cell("Publisher: the research service", 61.5, 125.0, 183.0, 136.5),
            cell("Issued by the director", 61.5, 141.0, 146.0, 152.5),
            cell("www.example.org", 61.5, 158.0, 131.0, 169.0),
        ];
        let mut regions = vec![
            region("text", 0.72, 61.2, 158.8, 120.0, 168.6),
            region("text", 0.69, 61.2, 109.4, 137.0, 120.0),
            region("text", 0.67, 61.1, 141.6, 132.0, 152.2),
            region("text", 0.66, 61.2, 125.5, 164.0, 136.1),
            region("text", 0.64, 60.9, 108.5, 183.6, 169.5),
        ];
        super::fit_regions_to_cells(&mut regions, &cells);
        assert_eq!(
            super::region_texts_exclusive(&regions, &cells),
            ["Published 2 April 2020 Publisher: the research service \
              Issued by the director www.example.org"]
        );
    }

    /// #1101 (`dotnet-csharp-language-reference` p. 791): a low-score `text`
    /// box over three paragraphs, with higher-score boxes over only the
    /// continuation lines of the first two, used to keep each paragraph's
    /// first line plus the third paragraph as one block. Each first line now
    /// joins the paragraph below it and the leftover paragraph is its own.
    #[test]
    fn a_text_box_over_paragraph_tails_gives_each_its_first_line() {
        let line = |text: &str, t: f32| cell(text, 64.0, t, 515.0, t + 10.5);
        let cells = vec![
            cell(
                "CS8091: A constructor cannot be extern",
                93.0,
                371.0,
                471.0,
                381.0,
            ),
            line("Constructors are allowed only in class and", 403.0),
            line("record struct types. You can't define them.", 423.0),
            line("Instead, pass parameters by value.", 444.0),
            line("You can declare extern constructors, however", 476.0),
            line("constructor calls to call another constructor.", 497.0),
            line(
                "In addition, the following warnings can be generated:",
                529.5,
            ),
            cell(
                "CS0824: Constructor is marked external.",
                93.0,
                561.0,
                300.0,
                571.0,
            ),
        ];
        let mut regions = vec![
            region("list_item", 0.9, 92.0, 370.0, 472.0, 382.0),
            region("text", 0.9, 63.0, 422.0, 516.0, 455.5),
            region("text", 0.9, 63.0, 496.0, 516.0, 508.5),
            region("text", 0.6, 63.0, 402.0, 518.0, 541.0),
            region("list_item", 0.9, 92.0, 560.0, 301.0, 572.0),
        ];
        super::fit_regions_to_cells(&mut regions, &cells);
        let cids = super::cluster_cids(&regions, &cells);
        super::order_regions(&mut regions, &cids, 595.0, 842.0, &[], |r| r);
        assert_eq!(
            super::region_texts_exclusive(&regions, &cells),
            [
                "CS8091: A constructor cannot be extern",
                "Constructors are allowed only in class and record struct types. \
                 You can't define them. Instead, pass parameters by value.",
                "You can declare extern constructors, however constructor calls \
                 to call another constructor.",
                "In addition, the following warnings can be generated:",
                "CS0824: Constructor is marked external.",
            ]
        );

        // A short line above a contained paragraph (a run-in title) is not
        // its first line: it stays a block of its own.
        let cells = vec![
            cell("Remarks", 64.0, 100.0, 120.0, 110.5),
            line("The body of the paragraph that the model boxed", 121.0),
            line("on its own, two lines long.", 142.0),
            line("A closing paragraph only the big box covers.", 174.0),
        ];
        let mut regions = vec![
            region("text", 0.9, 63.0, 120.0, 516.0, 153.0),
            region("text", 0.5, 63.0, 99.0, 516.0, 185.0),
        ];
        super::fit_regions_to_cells(&mut regions, &cells);
        let cids = super::cluster_cids(&regions, &cells);
        super::order_regions(&mut regions, &cids, 595.0, 842.0, &[], |r| r);
        assert_eq!(
            super::region_texts_exclusive(&regions, &cells),
            [
                "Remarks",
                "The body of the paragraph that the model boxed on its own, two lines long.",
                "A closing paragraph only the big box covers.",
            ]
        );

        // p. 522's shape: the container holds a paragraph's opening lines,
        // the contained box its tail — one paragraph again.
        let cells = vec![
            line("If none of a switch expression's patterns matches", 100.0),
            line(
                "an input value, the runtime throws an exception. It is a",
                121.0,
            ),
            line(
                "SwitchExpressionException. In most cases, the compiler",
                142.0,
            ),
            line("generates a warning.", 163.0),
        ];
        let mut regions = vec![
            region("text", 0.9, 63.0, 141.0, 516.0, 174.0),
            region("text", 0.5, 63.0, 99.0, 516.0, 175.0),
        ];
        super::fit_regions_to_cells(&mut regions, &cells);
        assert_eq!(
            super::region_texts_exclusive(&regions, &cells),
            [
                "If none of a switch expression's patterns matches an input value, \
                 the runtime throws an exception. It is a SwitchExpressionException. \
                 In most cases, the compiler generates a warning."
            ]
        );

        // A line that wrapped early before a long token is still full.
        let cells = vec![
            line(
                "If none of a switch expression's patterns matches an input",
                100.0,
            ),
            cell(
                "value, the runtime throws an exception, a",
                64.0,
                121.0,
                300.0,
                131.5,
            ),
            line(
                "System.Runtime.CompilerServices.SwitchExpressionException.",
                142.0,
            ),
        ];
        let mut regions = vec![
            region("text", 0.9, 63.0, 120.0, 516.0, 132.0),
            region("text", 0.5, 63.0, 99.0, 516.0, 154.0),
        ];
        super::fit_regions_to_cells(&mut regions, &cells);
        assert_eq!(regions.len(), 1);

        // Centred lines (2305.03393's affiliation over its e-mail line) are
        // no paragraph, however long the next line's word.
        let cells = vec![
            cell("IBM Research", 260.0, 100.0, 330.0, 110.5),
            cell(
                "{mly,ahn,nli,cau,taa}@zurich.ibm.com",
                200.0,
                115.0,
                390.0,
                125.5,
            ),
        ];
        let mut regions = vec![
            region("text", 0.9, 199.0, 114.0, 391.0, 126.0),
            region("text", 0.5, 199.0, 99.0, 391.0, 127.0),
        ];
        super::fit_regions_to_cells(&mut regions, &cells);
        assert_eq!(regions.len(), 2);

        // A box over two side-by-side columns is not a stack: left alone.
        let cells = vec![
            cell("left column one", 50.0, 100.0, 250.0, 110.0),
            cell("left column two", 50.0, 120.0, 250.0, 130.0),
            cell("right column one", 300.0, 100.0, 500.0, 110.0),
        ];
        let mut regions = vec![
            region("text", 0.9, 49.0, 99.0, 251.0, 131.0),
            region("text", 0.5, 49.0, 99.0, 501.0, 131.0),
        ];
        super::fit_regions_to_cells(&mut regions, &cells);
        assert_eq!(regions.len(), 2);
        assert_eq!(
            super::region_texts_exclusive(&regions, &cells),
            ["left column one left column two", "right column one"]
        );
    }

    /// #1107 (`dotnet-csharp-language-reference` pp. 1783, 1820): the same
    /// container over three paragraphs, but one contained box is the first
    /// paragraph's short last line — under half the stack's width, which the
    /// column guard read as a column, so the container kept every first line
    /// as one block. A one-line box at the stack's left edge, directly under
    /// a full container line, is a wrapped tail: the stack resolves. A box
    /// that narrow with another contained box beside it, or not under a
    /// container line, is still a column.
    #[test]
    fn a_contained_short_last_line_is_no_column() {
        let line = |text: &str, t: f32, r: f32| cell(text, 64.0, t, r, t + 9.0);
        let page = |tail: &str, tail_r: f32, lines: [&str; 6]| {
            let cells = vec![
                line(lines[0], 106.0, 520.0),
                line(tail, 125.0, tail_r),
                line(lines[1], 157.0, 520.0),
                line(lines[2], 176.0, 523.0),
                line(lines[3], 195.5, 515.0),
                line(lines[4], 215.0, 300.0),
                line(lines[5], 245.0, 500.0),
            ];
            let regions = vec![
                region("text", 0.9, 63.0, 124.0, tail_r + 1.0, 135.0),
                region("text", 0.9, 63.0, 175.0, 524.0, 225.0),
                region("text", 0.5, 63.0, 105.0, 521.0, 255.0),
            ];
            (regions, cells)
        };
        let resolve = |(mut regions, cells): (Vec<Region>, Vec<TextCell>)| {
            super::fit_regions_to_cells(&mut regions, &cells);
            let cids = super::cluster_cids(&regions, &cells);
            super::order_regions(&mut regions, &cids, 595.0, 842.0, &[], |r| r);
            super::region_texts_exclusive(&regions, &cells)
        };

        // p. 1783: `alias; using definition from 'File Name'`, 202 pt of 459.
        assert_eq!(
            resolve(page(
                "alias; using definition from 'File Name'",
                266.0,
                [
                    "The predefined type 'System.type name' is defined in multiple assemblies in the global",
                    "This error occurs when a predefined system type such as System.int32 is found in two",
                    "assemblies. One way this can happen is if you are referencing mscorlib from two",
                    "different places, such as trying to run the .NET Framework versions 1.0 and 1.1",
                    "side-byside.",
                    "The compiler will use the definition from only one of the assemblies.",
                ],
            )),
            [
                "The predefined type 'System.type name' is defined in multiple assemblies in the \
                 global alias; using definition from 'File Name'",
                "This error occurs when a predefined system type such as System.int32 is found in \
                 two assemblies. One way this can happen is if you are referencing mscorlib from \
                 two different places, such as trying to run the .NET Framework versions 1.0 and \
                 1.1 side-byside.",
                "The compiler will use the definition from only one of the assemblies.",
            ]
        );

        // p. 1820: a one-word last line, `assembly`, 49 pt wide.
        assert_eq!(
            resolve(page(
                "assembly",
                113.0,
                [
                    "Added modules must be marked with the CLSCompliant attribute to match the",
                    "A module that was compiled with the module element of the TargetType compiler",
                    "option was added to a compilation with AddModule. However, the module's",
                    "compliance with the Common Language Specification (CLS) does not agree with",
                    "the CLS state of the current compilation.",
                    "CLS compliance is indicated with the module attribute.",
                ],
            )),
            [
                "Added modules must be marked with the CLSCompliant attribute to match the assembly",
                "A module that was compiled with the module element of the TargetType compiler \
                 option was added to a compilation with AddModule. However, the module's \
                 compliance with the Common Language Specification (CLS) does not agree with \
                 the CLS state of the current compilation.",
                "CLS compliance is indicated with the module attribute.",
            ]
        );

        // Two narrow contained boxes side by side under a full container
        // line: columns, left to cell ownership.
        let cells = vec![
            line(
                "A full-width lead-in line that spans the whole box and",
                106.0,
                520.0,
            ),
            cell("left column", 64.0, 125.0, 250.0, 134.0),
            cell("right column", 300.0, 125.0, 500.0, 134.0),
        ];
        let mut regions = vec![
            region("text", 0.9, 63.0, 124.0, 251.0, 135.0),
            region("text", 0.9, 299.0, 124.0, 501.0, 135.0),
            region("text", 0.5, 63.0, 105.0, 521.0, 136.0),
        ];
        super::fit_regions_to_cells(&mut regions, &cells);
        assert_eq!(regions.len(), 3);

        // A short line far below the container line is no wrapped tail: the
        // container keeps its lines around it, as before.
        let cells = vec![
            line(
                "A full-width lead-in line that spans the whole box and",
                106.0,
                520.0,
            ),
            line("a short line", 160.0, 200.0),
            line(
                "A closing line the container alone covers, also full width.",
                190.0,
                520.0,
            ),
        ];
        let mut regions = vec![
            region("text", 0.9, 63.0, 159.0, 201.0, 170.0),
            region("text", 0.5, 63.0, 105.0, 521.0, 200.0),
        ];
        super::fit_regions_to_cells(&mut regions, &cells);
        assert_eq!(regions.len(), 2);
        assert!(super::region_texts_exclusive(&regions, &cells).contains(
            &"A full-width lead-in line that spans the whole box and \
                        A closing line the container alone covers, also full width."
                .to_string()
        ));
    }

    /// 2305.03393's Fig. 5 caption: the model box stops 0.08 pt above the
    /// two `_` cells under its file name (outline-tight boxes below the
    /// baseline), so they are orphans; a `μ` the box does claim then fits
    /// it down over them. docling folds an orphan only into a cluster whose
    /// raw box it touches and never reassigns a cell to a grown box, so the
    /// underscores stay items of their own; an orphan the raw box reaches
    /// still folds in.
    #[test]
    fn an_orphan_folds_only_into_a_raw_box_it_touches() {
        let cells = vec![
            cell("\"PMC2807444", 134.8, 430.3, 193.0, 436.9),
            cell("_", 193.0, 438.52, 200.2, 438.92),
            cell("006", 200.2, 430.7, 214.0, 436.9),
            cell("_", 214.0, 438.52, 221.1, 438.92),
            cell("00.png\" PubTabNet.", 221.1, 430.3, 304.7, 438.49),
            cell("μ", 342.6, 430.2, 344.8, 439.72),
        ];
        let mut regions = vec![region("caption", 0.96, 134.0, 396.6, 480.4, 438.44)];
        super::add_orphan_regions(&mut regions, &cells);
        assert_eq!(regions.len(), 3, "two orphans");
        super::fit_regions_to_cells(&mut regions, &cells);
        assert_eq!(regions.len(), 3, "neither folds into the grown caption");
        assert_eq!(
            super::region_texts_exclusive(&regions, &cells),
            ["\"PMC2807444 006 00.png\" PubTabNet. μ", "_", "_"]
        );

        // A raw box that reaches the orphan takes it in.
        let mut regions = vec![region("caption", 0.96, 134.0, 396.6, 480.4, 438.6)];
        super::add_orphan_regions(&mut regions, &cells);
        super::fit_regions_to_cells(&mut regions, &cells);
        assert_eq!(regions.len(), 1);
    }

    /// #419: fitted to its cells, a model box that cut a line in half no longer
    /// overlaps the orphan that line became, so the orphan orders where it
    /// reads; unfitted, the same page strands the line after the paragraph.
    #[test]
    fn fitting_boxes_to_cells_puts_a_sliced_line_back_in_order() {
        let (mut regions, cells) = sliced_paragraph();
        super::add_orphan_regions(&mut regions, &cells);
        assert_eq!(regions.len(), 5, "two orphan lines");
        // The defect, for the record: C (top 216) is not strictly below the
        // orphan at 210.5–221.5, so the vertical pass alone orders C first.
        // The slivers are 1.5 pt, inside the 0.25 % of the page height
        // docling#4276 lets consecutive text overlap, so its link already
        // reads each orphan after the box above it, unfitted too.
        assert_eq!(
            ordered_texts(&regions, &cells),
            [
                "The missi",
                "highly ex",
                "actually ",
                "about pro",
                "will be l"
            ]
        );

        super::fit_regions_to_cells(&mut regions, &cells);
        assert_eq!(regions.len(), 5);
        // A ends on its last claimed line, C starts on its only one.
        assert_eq!((regions[0].t, regions[0].b), (135.0, 170.0));
        assert_eq!((regions[2].t, regions[2].b), (223.0, 234.0));
        assert_eq!(
            ordered_texts(&regions, &cells),
            [
                "The missi",
                "highly ex",
                "actually ",
                "about pro",
                "will be l"
            ]
        );
    }

    /// An orphan the fitted paragraph box surrounds (a short middle line the
    /// narrow model box only grazed while claiming the lines around it) is
    /// folded into the paragraph — the raw box touches it, as docling's
    /// merge index requires; an empty regular box goes away, a formula stays,
    /// a picture is never refitted, and a page with no cells is left
    /// untouched.
    #[test]
    fn fitting_folds_surrounded_orphans_and_drops_empty_regulars() {
        let wide = |text: &str, t: f32| cell(text, 60.0, t, 400.0, t + 11.0);
        let cells = vec![
            wide("first line of the paragraph", 100.0),
            cell("stray", 150.0, 112.0, 400.0, 123.0), // a 0.2 graze: unclaimed
            wide("third line of the paragraph", 124.0),
        ];
        let mut regions = vec![
            // Narrow box: claims the wide lines at 0.41, misses the short one.
            region("text", 0.9, 60.0, 98.0, 200.0, 136.0),
            region("section_header", 0.8, 60.0, 300.0, 200.0, 320.0), // no cells
            region("formula", 0.8, 60.0, 340.0, 200.0, 360.0),        // no cells, kept
            region("picture", 0.8, 0.0, 400.0, 500.0, 600.0),
        ];
        super::add_orphan_regions(&mut regions, &cells);
        assert_eq!(regions.len(), 5, "the short line became an orphan");
        super::fit_regions_to_cells(&mut regions, &cells);
        let labels: Vec<&str> = regions.iter().map(|r| r.label).collect();
        assert_eq!(labels, ["text", "formula", "picture"]);
        let para = &regions[0];
        assert_eq!(
            (para.l, para.t, para.r, para.b),
            (60.0, 100.0, 400.0, 135.0)
        );
        assert_eq!(
            super::region_texts_exclusive(&regions, &cells)[0],
            "first line of the paragraph stray third line of the paragraph"
        );
        assert_eq!(
            (regions[2].t, regions[2].b),
            (400.0, 600.0),
            "picture untouched"
        );

        let mut untouched = vec![region("text", 0.9, 0.0, 0.0, 10.0, 10.0)];
        super::fit_regions_to_cells(&mut untouched, &[]);
        assert_eq!(untouched.len(), 1, "no cells yet: nothing dropped");
    }

    /// #609: one `text` region over a checklist whose lines each have a drawn
    /// square in front splits into a checkbox region per boxed line — the
    /// wrapped second line of an option stays with it, the intro line above
    /// the first square keeps the region's label, and a ticked square gives
    /// `checkbox_selected`. Without squares nothing changes.
    #[test]
    fn checklist_lines_with_squares_split_into_checkbox_regions() {
        use crate::checkbox::CheckBox;
        let cells = vec![
            cell("Pick any:", 100.0, 90.0, 160.0, 100.0),
            cell("First option", 120.0, 110.0, 180.0, 120.0),
            cell("Second option that", 120.0, 129.0, 200.0, 139.0),
            cell("wraps onto a line", 120.0, 141.0, 196.0, 151.0),
            cell("Third option", 120.0, 160.0, 182.0, 170.0),
        ];
        let sq = |t: f32, checked| CheckBox {
            l: 100.0,
            t,
            r: 112.0,
            b: t + 12.0,
            checked,
        };
        let boxes = [sq(109.0, false), sq(128.0, true), sq(159.0, false)];
        let block = || vec![region("text", 0.6, 100.0, 90.0, 200.0, 170.0)];

        let mut regions = block();
        super::split_checkbox_lines(&mut regions, &cells, &boxes);
        let texts = super::region_texts_exclusive(&regions, &cells);
        let got: Vec<(&str, &str)> = regions
            .iter()
            .zip(&texts)
            .map(|(r, t)| (r.label, t.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("text", "Pick any:"),
                ("checkbox_unselected", "First option"),
                ("checkbox_selected", "Second option that wraps onto a line"),
                ("checkbox_unselected", "Third option"),
            ]
        );
        // A checkbox region spans its square and its line(s).
        assert_eq!((regions[2].l, regions[2].t), (100.0, 128.0));
        assert_eq!((regions[2].r, regions[2].b), (200.0, 151.0));

        let shape = |rs: &[Region]| -> Vec<(&'static str, [f32; 4])> {
            rs.iter().map(|r| (r.label, [r.l, r.t, r.r, r.b])).collect()
        };
        let mut untouched = block();
        super::split_checkbox_lines(&mut untouched, &cells, &[]);
        assert_eq!(shape(&untouched), shape(&block()));
        // A square far left of the text (a margin mark), or one the text
        // sits inside (a comb field), does not make a checkbox.
        for far in [
            CheckBox {
                l: 40.0,
                r: 52.0,
                ..sq(109.0, false)
            },
            CheckBox {
                l: 115.0,
                r: 127.0,
                ..sq(109.0, false)
            },
        ] {
            let mut regions = block();
            super::split_checkbox_lines(&mut regions, &cells, &[far]);
            assert_eq!(shape(&regions), shape(&block()));
        }
        // A square around a digit of its own — a drawing's callout, set
        // beside the legend line it happens to face — is a frame, not a box.
        let mut with_callout = cells.clone();
        with_callout.push(cell("3", 103.0, 110.0, 109.0, 120.0));
        let mut regions = block();
        super::split_checkbox_lines(&mut regions, &with_callout, &[sq(109.0, false)]);
        assert_eq!(shape(&regions), shape(&block()));
        // A tick typed into the box is no callout: the square still marks
        // its line, as it does with nothing inside. (The region starts at
        // the labels here; a tick the region owns opens the line itself and
        // the square, now around the line's start, marks nothing.)
        let labels = || vec![region("text", 0.6, 118.0, 90.0, 200.0, 170.0)];
        for tick in ["X", "x", "v", "V", "\u{2714}"] {
            let mut ticked = cells.clone();
            ticked.push(cell(tick, 103.0, 110.0, 109.0, 120.0));
            let mut regions = labels();
            super::split_checkbox_lines(&mut regions, &ticked, &[sq(109.0, true)]);
            let texts = super::region_texts_exclusive(&regions, &ticked);
            let got: Vec<(&str, &str)> = regions
                .iter()
                .zip(&texts)
                .map(|(r, t)| (r.label, t.as_str()))
                .collect();
            assert_eq!(got[1].0, "checkbox_selected", "{tick}: {got:?}");
            assert!(got[1].1.starts_with("First option"), "{tick}: {got:?}");
        }
        // The same square around two letters is a frame again.
        let mut framed = cells.clone();
        framed.push(cell("Xa", 103.0, 110.0, 109.0, 120.0));
        let mut regions = labels();
        super::split_checkbox_lines(&mut regions, &framed, &[sq(109.0, true)]);
        assert_eq!(shape(&regions), shape(&labels()));
    }

    /// #609: a ballot-box glyph opening a line marks a checkbox item like a
    /// drawn square — `☐` unchecked, `☒` checked, the glyph stripped from the
    /// label at emission — while a line holding two boxes (`☐ Yes ☐ No`)
    /// stays text of its own.
    #[test]
    fn checklist_lines_opening_with_a_ballot_box_split_into_checkbox_regions() {
        let cells = vec![
            cell("Options:", 100.0, 90.0, 150.0, 100.0),
            cell("\u{2610} Tea", 100.0, 110.0, 140.0, 120.0),
            cell("\u{2612} Coffee", 100.0, 130.0, 150.0, 140.0),
            cell("\u{2610} Yes \u{2610} No", 100.0, 150.0, 170.0, 160.0),
        ];
        let mut regions = vec![region("text", 0.6, 100.0, 90.0, 170.0, 160.0)];
        super::split_checkbox_lines(&mut regions, &cells, &[]);
        let texts = super::region_texts_exclusive(&regions, &cells);
        let got: Vec<(&str, &str)> = regions
            .iter()
            .zip(&texts)
            .map(|(r, t)| match r.label {
                "text" => (r.label, t.as_str()),
                _ => (r.label, super::strip_checkbox_glyph(t)),
            })
            .collect();
        assert_eq!(
            got,
            [
                ("text", "Options:"),
                ("checkbox_unselected", "Tea"),
                ("checkbox_selected", "Coffee"),
                // Two boxes on one line: its own text, the item closed.
                ("text", "\u{2610} Yes \u{2610} No"),
            ]
        );
        assert_eq!(super::strip_checkbox_glyph("  \u{2611}  Done"), "Done");
        assert_eq!(super::strip_checkbox_glyph("No box"), "No box");
    }

    #[test]
    fn only_note_calls_move_behind_their_line() {
        for t in ["(Anm. 1)", "[3]", "12", "*", "†", "¹²", "1,2"] {
            assert!(looks_like_note_call(t), "{t}");
        }
        // Figure labels a size smaller than their neighbours stay put.
        for t in [
            "be",
            "perfect",
            "C",
            "apply",
            "RoPE",
            "",
            ",",
            "(this is a long aside)",
        ] {
            assert!(!looks_like_note_call(t), "{t}");
        }
        let cell = |text: &str, l: f32, t: f32, r: f32, b: f32| TextCell {
            text: text.into(),
            l,
            t,
            r,
            b,
        };
        let host = cell("und die Belegschaft besteht.", 100.0, 100.0, 300.0, 112.0);
        assert!(is_note_of(
            &cell("(Anm. 1)", 302.0, 98.0, 330.0, 106.0),
            &host
        ));
        assert!(!is_note_of(
            &cell("perfect", 302.0, 98.0, 330.0, 106.0),
            &host
        ));
    }

    /// docling#3929 `TestSanitizeTextArabicPresentationForms` (#1001): shaped
    /// Arabic folds to the canonical letters, per run — other scripts' NFKC
    /// compatibility forms are left alone.
    #[test]
    fn arabic_presentation_forms_fold_like_docling() {
        assert_eq!(clean_text("ﻣﺎﺮﺱ"), "مارس");
        assert_eq!(clean_text("ﻻ"), "لا");
        assert_eq!(clean_text("ﭘ"), "پ");
        assert!(clean_text("ﺍﻟﺤﺮﺱ").contains("الحرس"));
        assert_eq!(clean_text("مرحبا"), "مرحبا");
        assert_eq!(clean_text("x²"), "x²");
        assert_eq!(clean_text("H₂O"), "H₂O");
        let fullwidth: String = [0xFF46, 0xFF55, 0xFF4C, 0xFF4C]
            .iter()
            .map(|&c| char::from_u32(c).unwrap())
            .collect();
        assert_eq!(clean_text(&fullwidth), fullwidth);
        assert_eq!(clean_text("2024 ﻣﺎﺮﺱ x²"), "2024 مارس x²");
    }

    /// docling#5069's ligature map (#1001): `ﬅ` is `ſt` → `st`, Dutch `Ĳ`/`ĳ`
    /// spell out, the spurious U+F0A0 glyph goes and a real word boundary
    /// after it stays.
    #[test]
    fn ligatures_and_the_private_use_glyph_fold_like_docling() {
        assert_eq!(clean_text("\u{FB05}ar \u{FB06}op"), "star stop");
        assert_eq!(clean_text("\u{132} is \u{133}s"), "IJ is ijs");
        assert_eq!(clean_text("hello\u{F0A0} world"), "hello world");
        assert_eq!(clean_text("con\u{FB01}gure"), "configure");
    }

    /// docling#5069: TableFormer cells get body text's folds (they kept
    /// `it’s`, `“quoted”`, `• dot` and shaped Arabic), unless
    /// `pdf_keep_typography` keeps the typography.
    #[test]
    fn table_cells_are_normalized_like_body_text() {
        use super::{normalize_grid, TableGrid, TypographyScope};
        let grid = || TableGrid {
            rows: vec![vec![
                "it\u{2019}s".into(),
                "\u{201c}quoted\u{201d}".into(),
                "\u{2022} dot".into(),
                "ﻣﺎﺮﺱ".into(),
            ]],
            cells: vec![docling_core::TableCell {
                text: "\u{201c}a\u{FB01}\u{201d}".into(),
                bbox: None,
                start_row: 0,
                start_col: 0,
                row_span: 1,
                col_span: 1,
                column_header: false,
                row_header: false,
                row_section: false,
            }],
        };
        let g = normalize_grid(grid());
        assert_eq!(g.rows[0], ["it's", "\"quoted\"", "\u{b7} dot", "مارس"]);
        assert_eq!(g.cells[0].text, "\"afi\"");
        let _keep = TypographyScope::set(true);
        let g = normalize_grid(grid());
        assert_eq!(
            g.rows[0],
            [
                "it\u{2019}s",
                "\u{201c}quoted\u{201d}",
                "\u{2022} dot",
                "مارس"
            ]
        );
    }

    /// Tables off, on a Texas oversize permit whose company name, permit
    /// number, US DOT number, plate, and route have been blanked
    /// (`tests/data/tx_osow_anonymized.pdf`). Layout still marked four
    /// tables; these are the boxes docling.rs 2.84.0 drew, bottom-left page
    /// points. docling emits an empty table. This port keeps `Axle:` and
    /// `Miles` as text. Those are the words the grid used to swallow.
    #[test]
    fn tables_off_keeps_permit_words_as_boxed_text() {
        use crate::layout::Region;
        use crate::textparse::PageTextParser;

        // (page index, l, top, r, bottom) in a bottom-left origin.
        const TABLES_BL: [(usize, f32, f32, f32, f32); 4] = [
            (0, 37.19, 552.56, 352.12, 483.49),
            (1, 30.21, 304.24, 567.11, 105.25),
            (2, 29.05, 715.37, 567.11, 106.89),
            (3, 30.21, 712.08, 567.11, 615.05),
        ];

        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/tx_osow_anonymized.pdf"
        ))
        .expect("anonymized permit");
        let mut parser = PageTextParser::open(&bytes).expect("permit text layer");
        assert_eq!(parser.page_count(), 4);

        let mut axle_text = false;
        let mut miles_text = false;
        let mut axle_table = false;
        let mut miles_table = false;

        for page_i in 0..parser.page_count() {
            let page = parser.text_page(page_i);
            let h = page.height;
            let mut regions: Vec<Region> = TABLES_BL
                .into_iter()
                .filter(|t| t.0 == page_i)
                .map(|(_, l, top, r, bottom)| Region {
                    label: "table",
                    score: 0.9,
                    l,
                    t: h - top,
                    r,
                    b: h - bottom,
                })
                .collect();
            // Tables off, after OCR: the text layer is already in `page.cells`.
            // The same helper the pipeline calls once the table crops exist.
            super::release_unstructured_tables_after_ocr(&mut regions, &page.cells);
            let n = regions.len();
            let (nodes, _) =
                super::assemble_page(&page, regions, &vec![None; n], &vec![None; n], None);
            for node in &nodes {
                note_permit_words(
                    node,
                    false,
                    &mut axle_text,
                    &mut miles_text,
                    &mut axle_table,
                    &mut miles_table,
                );
            }
        }

        assert!(
            axle_text && miles_text && !axle_table && !miles_table,
            "Axle: text={axle_text} table={axle_table}; Miles text={miles_text} table={miles_table}"
        );
    }

    /// A scan has no text layer. OCR reads the table crop while the region
    /// still exists and appends those cells. Releasing the region first drops
    /// the crop, and without the text detector the words are gone.
    #[test]
    fn tables_off_keeps_scanned_table_words_as_text() {
        use crate::layout::Region;
        use crate::pdfium_backend::{PdfPage, TextCell};

        let cells = vec![TextCell {
            text: "Axle:".into(),
            l: 40.0,
            t: 100.0,
            r: 90.0,
            b: 112.0,
        }];
        let mut regions = vec![Region {
            label: "table",
            score: 0.9,
            l: 30.0,
            t: 90.0,
            r: 220.0,
            b: 180.0,
        }];
        assert!(
            regions.iter().any(|r| r.label == "table"),
            "the table region has to survive until OCR has read its crop"
        );
        super::release_unstructured_tables_after_ocr(&mut regions, &cells);
        assert!(regions
            .iter()
            .all(|r| r.label != "table" && r.label != "document_index"));
        let page = PdfPage::from_cells(600.0, 800.0, 1.0, cells);
        let n = regions.len();
        let (nodes, _) = super::assemble_page(&page, regions, &vec![None; n], &vec![None; n], None);
        let mut axle_text = false;
        let mut axle_table = false;
        let mut miles_text = false;
        let mut miles_table = false;
        for node in &nodes {
            note_permit_words(
                node,
                false,
                &mut axle_text,
                &mut miles_text,
                &mut axle_table,
                &mut miles_table,
            );
        }
        assert!(
            axle_text && !axle_table,
            "scanned Axle: text={axle_text} table={axle_table}"
        );
    }

    fn note_permit_words(
        node: &docling_core::Node,
        located: bool,
        axle_text: &mut bool,
        miles_text: &mut bool,
        axle_table: &mut bool,
        miles_table: &mut bool,
    ) {
        match node {
            docling_core::Node::Located { inner, .. } => {
                note_permit_words(inner, true, axle_text, miles_text, axle_table, miles_table);
            }
            docling_core::Node::Table(table) => {
                for cell in table.rows.iter().flatten() {
                    if cell.contains("Axle:") {
                        *axle_table = true;
                    }
                    if cell.contains("Miles") {
                        *miles_table = true;
                    }
                }
            }
            docling_core::Node::Paragraph { text }
            | docling_core::Node::Heading { text, .. }
            | docling_core::Node::ListItem { text, .. }
                if located =>
            {
                if text.contains("Axle:") {
                    *axle_text = true;
                }
                if text.contains("Miles") {
                    *miles_text = true;
                }
            }
            _ => {}
        }
    }
}
