//! Per-page outcome of a paged conversion (#1405): which route each page's
//! text came from and how much text it produced — so a page that converted
//! to *nothing* (a blank scan, an unreadable page, a missing OCR model) is
//! reported instead of vanishing into an otherwise successful result.
//!
//! A docling.rs extension: docling's `ConversionResult` carries only the
//! page confidence scores (`confidence.pages`), from which a caller has to
//! infer an empty page. The report here is read off the finished
//! [`DoclingDocument`] — the [`Node::PageInfo`] marker the PDF/image
//! pipeline emits for every page (empty ones included) and the confidence
//! report it fills — so every path that ends with a document (the
//! converter, the warm pipelines of the CLI batch and docling-serve, the
//! streamed Markdown) reports the same pages the same way.

use std::collections::BTreeMap;

use docling_core::{DoclingDocument, MarkdownExportOptions, Node};

use crate::format::InputFormat;

/// Where a page's text came from, read off the page's confidence scores
/// (docling assigns `parse_score` when the page had a text layer and
/// `ocr_score` when OCR recognized cells on it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageRoute {
    /// The PDF text layer, no OCR.
    TextLayer,
    /// OCR only — a scan, an image input, or a page whose text layer was
    /// discarded (`force_full_page_ocr`, `force_ocr_pages`, `ocr_mode`).
    Ocr,
    /// Both: a text layer and OCR'd cells (a text page with a scanned
    /// figure, a broken text layer replaced by OCR).
    Mixed,
    /// Neither produced anything: no text layer and nothing OCR read — a
    /// blank page, or a scan with OCR off or unavailable.
    None,
    /// The conversion recorded no scores for the page: the remote-VLM
    /// pipeline, and the streamed Markdown path, which emits pages before
    /// any report exists.
    Unknown,
}

impl PageRoute {
    /// The wire spelling every surface reports: `text_layer`, `ocr`,
    /// `mixed`, `none`, `unknown`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TextLayer => "text_layer",
            Self::Ocr => "ocr",
            Self::Mixed => "mixed",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }
}

/// One converted page's outcome — see the [module docs](self).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageReport {
    /// The real 1-based page number (`page_range` windows keep theirs).
    pub page_no: usize,
    pub route: PageRoute,
    /// Non-whitespace characters of the page's body text, as the plain-text
    /// export writes it with the text inside pictures included. `0` is an
    /// empty page.
    pub chars: usize,
    /// The page's mean OCR recognition confidence, when OCR read anything
    /// (the confidence report's `ocr_score`).
    pub ocr_score: Option<f64>,
    /// The page's text-layer quality, when it had a text layer (the
    /// confidence report's `parse_score`: 10th-percentile cell quality).
    pub parse_score: Option<f64>,
}

impl PageReport {
    /// Whether the page produced no text at all.
    pub fn is_empty(&self) -> bool {
        self.chars == 0
    }

    /// The report as JSON — `{"page_no", "route", "chars", "ocr_score",
    /// "parse_score"}`, what serve and the Python binding return.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "page_no": self.page_no,
            "route": self.route.as_str(),
            "chars": self.chars,
            "ocr_score": self.ocr_score,
            "parse_score": self.parse_score,
        })
    }

    /// The one-line description every surface warns with: `page 2 produced
    /// no text (route: none, ocr_score: n/a, parse_score: n/a)` — the
    /// scores say *why* (no text layer and nothing OCR'd, or OCR that read
    /// only noise) without a look at the confidence report.
    pub fn describe(&self) -> String {
        let what = if self.is_empty() {
            "produced no text".to_string()
        } else {
            format!("produced {} characters", self.chars)
        };
        format!("page {} {what} ({})", self.page_no, self.scores())
    }

    /// `route: none, ocr_score: n/a, parse_score: 0.93` — the route and the
    /// two scores, two decimals, `n/a` when unset.
    pub fn scores(&self) -> String {
        let score = |s: Option<f64>| s.map_or_else(|| "n/a".to_string(), |v| format!("{v:.2}"));
        format!(
            "route: {}, ocr_score: {}, parse_score: {}",
            self.route.as_str(),
            score(self.ocr_score),
            score(self.parse_score)
        )
    }
}

/// The formats a page report is made for: the ones the PDF/image pipeline
/// reads page by page and whose text can silently fail to come out (a
/// scan). Slide decks and spreadsheets also mark their slides and sheets as
/// pages, but an empty one there is the author's, not a failed read.
pub fn reports_pages(format: InputFormat) -> bool {
    matches!(
        format,
        InputFormat::Pdf | InputFormat::Image | InputFormat::MetsGbs | InputFormat::Djvu
    )
}

/// The per-page report of a converted document, in page order; empty for a
/// format [`reports_pages`] leaves out and for a document without page
/// markers.
pub fn page_reports(doc: &DoclingDocument, format: InputFormat) -> Vec<PageReport> {
    if !reports_pages(format) {
        return Vec::new();
    }
    let mut counter = PageTextCounter::default();
    counter.push(doc.nodes());
    counter.finish(doc.confidence.as_ref())
}

/// The 1-based numbers of the pages that produced no text.
pub fn empty_pages(reports: &[PageReport]) -> Vec<usize> {
    reports
        .iter()
        .filter(|r| r.is_empty())
        .map(|r| r.page_no)
        .collect()
}

/// Counts each page's text over the document's nodes, fed whole or in the
/// page batches the streamed Markdown path receives.
#[derive(Debug, Default)]
pub(crate) struct PageTextCounter {
    /// `(page_no, chars)` in page order.
    pages: Vec<(usize, usize)>,
    /// Joined-paragraph continuations (#1127) still waiting for their page:
    /// `(page markers still to pass, chars)`.
    pending: Vec<(usize, usize)>,
}

impl PageTextCounter {
    /// Count a run of nodes. A run may start mid-page (nodes before its
    /// first marker belong to the page open from the previous run).
    pub(crate) fn push(&mut self, nodes: &[Node]) {
        let mut start = 0;
        for (i, node) in nodes.iter().enumerate() {
            match node {
                Node::PageInfo { page_no, .. } => {
                    self.count(&nodes[start..i]);
                    start = i + 1;
                    // `0` = not yet numbered (the document-level collector
                    // stamps the real number); fall back to the ordinal.
                    let page_no = if *page_no == 0 {
                        self.pages.len() + 1
                    } else {
                        *page_no
                    };
                    let mut chars = 0;
                    self.pending.retain_mut(|(skip, c)| {
                        *skip -= 1;
                        if *skip == 0 {
                            chars += *c;
                        }
                        *skip > 0
                    });
                    self.pages.push((page_no, chars));
                }
                // A paragraph joined across a page break keeps its text on
                // its first page, but the continuation's part is the later
                // page's content: without it a page holding nothing but the
                // end of the previous page's paragraph would read as empty.
                Node::ProvContinuation {
                    span, page_skip, ..
                } if *page_skip > 0 => {
                    self.pending
                        .push((*page_skip, span[1].saturating_sub(span[0])));
                }
                _ => {}
            }
        }
        self.count(&nodes[start..]);
    }

    /// Add a page segment's characters to the page open now.
    fn count(&mut self, segment: &[Node]) {
        let Some((_, chars)) = self.pages.last_mut() else {
            return;
        };
        if segment.is_empty() {
            return;
        }
        let mut doc = DoclingDocument::new("");
        doc.set_nodes(segment.to_vec());
        let options = MarkdownExportOptions {
            traverse_pictures: true,
            ..MarkdownExportOptions::plain_text()
        };
        let (text, _) = doc.export_to_markdown_with_options(&options);
        *chars += text.chars().filter(|c| !c.is_whitespace()).count();
    }

    /// The reports, routes read off `confidence` (pages it lacks are
    /// [`PageRoute::Unknown`]).
    pub(crate) fn finish(
        self,
        confidence: Option<&docling_core::ConfidenceReport>,
    ) -> Vec<PageReport> {
        // A page counted twice (a marker repeated across runs) keeps one
        // entry with the text of both.
        let mut merged: BTreeMap<usize, usize> = BTreeMap::new();
        let mut order = Vec::new();
        for (page_no, chars) in self.pages {
            let entry = merged.entry(page_no).or_insert_with(|| {
                order.push(page_no);
                0
            });
            *entry += chars;
        }
        order
            .into_iter()
            .map(|page_no| {
                let scores = confidence.and_then(|c| c.pages.get(&page_no));
                // A page selected for OCR (#1410) keeps the `parse_score` of
                // a text layer it was not read from.
                let layer_used = !confidence.is_some_and(|c| c.is_forced_ocr(page_no));
                let route = match scores {
                    None => PageRoute::Unknown,
                    Some(s) => match (layer_used && s.parse_score.is_some(), s.ocr_score.is_some())
                    {
                        (true, false) => PageRoute::TextLayer,
                        (false, true) => PageRoute::Ocr,
                        (true, true) => PageRoute::Mixed,
                        (false, false) => PageRoute::None,
                    },
                };
                PageReport {
                    page_no,
                    route,
                    chars: merged[&page_no],
                    ocr_score: scores.and_then(|s| s.ocr_score),
                    parse_score: scores.and_then(|s| s.parse_score),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use docling_core::confidence::PageConfidence;
    use docling_core::ConfidenceReport;

    fn page(page_no: usize) -> Node {
        Node::PageInfo {
            page_no,
            width: 612.0,
            height: 792.0,
        }
    }

    fn para(text: &str) -> Node {
        Node::Paragraph { text: text.into() }
    }

    #[test]
    fn a_page_without_text_is_reported_empty() {
        let mut doc = DoclingDocument::new("t");
        doc.set_nodes(vec![
            page(1),
            para("Hello world"),
            page(2),
            page(3),
            para("Bye"),
        ]);
        let reports = page_reports(&doc, InputFormat::Pdf);
        let chars: Vec<(usize, usize)> = reports.iter().map(|r| (r.page_no, r.chars)).collect();
        assert_eq!(chars, vec![(1, 10), (2, 0), (3, 3)]);
        assert_eq!(empty_pages(&reports), vec![2]);
        assert!(reports.iter().all(|r| r.route == PageRoute::Unknown));
    }

    #[test]
    fn routes_come_from_the_confidence_scores() {
        let mut doc = DoclingDocument::new("t");
        doc.set_nodes(vec![
            page(4),
            para("a"),
            page(5),
            para("b"),
            page(6),
            page(7),
        ]);
        let score = |parse: Option<f64>, ocr: Option<f64>| PageConfidence {
            parse_score: parse,
            ocr_score: ocr,
            ..Default::default()
        };
        doc.confidence = Some(ConfidenceReport::from_pages(BTreeMap::from([
            (4, score(Some(1.0), None)),
            (5, score(None, Some(0.9))),
            (6, score(None, None)),
            (7, score(Some(1.0), Some(0.5))),
        ])));
        let reports = page_reports(&doc, InputFormat::Pdf);
        let routes: Vec<&str> = reports.iter().map(|r| r.route.as_str()).collect();
        assert_eq!(routes, vec!["text_layer", "ocr", "none", "mixed"]);
        assert_eq!(reports[1].ocr_score, Some(0.9));
        assert_eq!(
            reports[2].describe(),
            "page 6 produced no text (route: none, ocr_score: n/a, parse_score: n/a)"
        );
        assert_eq!(
            reports[3].describe(),
            "page 7 produced no text (route: mixed, ocr_score: 0.50, parse_score: 1.00)"
        );
        assert_eq!(empty_pages(&reports), vec![6, 7]);
    }

    /// #1410: a page selected for OCR is an OCR page although its
    /// `parse_score` still rates the layer it was not read from; the page
    /// beside it that used both stays `mixed`, and one OCR read nothing on
    /// is `none`, as under a document-wide force.
    #[test]
    fn a_page_forced_to_ocr_is_not_mixed() {
        let mut doc = DoclingDocument::new("t");
        doc.set_nodes(vec![page(1), para("a"), page(2), para("b"), page(3)]);
        let score = |ocr: Option<f64>| PageConfidence {
            parse_score: Some(1.0),
            ocr_score: ocr,
            ..Default::default()
        };
        doc.confidence = Some(
            ConfidenceReport::from_pages(BTreeMap::from([
                (1, score(Some(0.9))),
                (2, score(Some(0.9))),
                (3, score(None)),
            ]))
            .with_forced_ocr(2)
            .with_forced_ocr(3),
        );
        let reports = page_reports(&doc, InputFormat::Pdf);
        let routes: Vec<&str> = reports.iter().map(|r| r.route.as_str()).collect();
        assert_eq!(routes, vec!["mixed", "ocr", "none"]);
        assert_eq!(reports[1].parse_score, Some(1.0));
    }

    #[test]
    fn a_continuation_counts_on_its_own_page() {
        let mut doc = DoclingDocument::new("t");
        doc.set_nodes(vec![
            page(1),
            para("first half second half"),
            Node::ProvContinuation {
                location: [0, 0, 10, 10],
                prev_end: 11,
                span: [11, 22],
                page_skip: 1,
                exact: None,
            },
            page(2),
        ]);
        let reports = page_reports(&doc, InputFormat::Pdf);
        assert_eq!(empty_pages(&reports), Vec::<usize>::new());
        assert_eq!(reports[1].chars, 11);
    }

    #[test]
    fn batches_split_mid_page_add_up() {
        let mut counter = PageTextCounter::default();
        counter.push(&[page(1), para("abc")]);
        counter.push(&[para("de"), page(2)]);
        let reports = counter.finish(None);
        assert_eq!(reports[0].chars, 5);
        assert!(reports[1].is_empty());
    }

    #[test]
    fn only_paged_scan_formats_are_reported() {
        let mut doc = DoclingDocument::new("t");
        doc.set_nodes(vec![page(1)]);
        assert!(page_reports(&doc, InputFormat::Pptx).is_empty());
        assert_eq!(page_reports(&doc, InputFormat::Image).len(), 1);
    }
}
