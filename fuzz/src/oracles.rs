//! Shared non-crash oracles executed after successful document conversion.
//!
//! All harnesses assume default `DOCLING_RS_*` environment configuration
//! (`scripts/fuzz/run_all.sh` unsets them before running) so default-config
//! allocation, timeout, and sanitization bugs are caught immediately.

use docling::{ConversionError, DocumentConverter, InputFormat, SourceDocument, TextLayerOnly};
use docling_core::chunker::{ChunkTokenizer, HierarchicalChunker, HybridChunker};
use docling_core::DoclingDocument;
use pulldown_cmark::{Event, Options, Parser, Tag};

/// Lightweight deterministic tokenizer for exercising `HybridChunker` without
/// loading HuggingFace model weights.
pub struct SimpleWhitespaceTokenizer {
    pub max_tokens: usize,
}

impl ChunkTokenizer for SimpleWhitespaceTokenizer {
    fn count_tokens(&self, text: &str) -> usize {
        text.split_whitespace().count()
    }

    fn max_tokens(&self) -> usize {
        self.max_tokens
    }
}

/// Shared post-conversion export, XSS hyperlink, JSON round-trip, chunking,
/// and output amplification checks.
///
/// The output amplification bound is `max(input_len * 2_000, 8 MiB)`: large
/// enough to accommodate legitimate structural markup expansion on small inputs
/// (such as sparse spreadsheets or dense HTML tables) while still catching
/// runaway amplification bugs before exhausting runner memory.
pub fn verify_post_conversion_chain(doc: &DoclingDocument, input_len: usize) {
    // 1. Export through major serializers (many bugs live in export, not parse).
    let md = doc.export_to_markdown();
    let html = doc.export_to_html();
    let json = doc.export_to_json();

    // 2. Output sanitization oracle (hyperlink safety rules).
    assert_no_dangerous_live_links(&md, &html);

    // 3. Re-parse exported JSON to catch serializer/deserializer asymmetry or cycles.
    if json.len() <= 2 * 1024 * 1024 {
        let reparsed = SourceDocument::from_bytes(
            "roundtrip.json",
            InputFormat::JsonDocling,
            json.into_bytes(),
        );
        let res = DocumentConverter::new()
            .text_layer_only(TextLayerOnly::On)
            .convert(reparsed);
        assert!(
            !matches!(res, Err(ConversionError::Panic(_))),
            "backend panicked while re-parsing exported JSON: {res:?}"
        );
    }

    // 4. Chunking oracle (catches item-tree / ref panics).
    let _ = HierarchicalChunker.chunk(doc);
    let hybrid = HybridChunker::new(SimpleWhitespaceTokenizer { max_tokens: 64 });
    let _ = hybrid.chunk(doc);

    // 5. Output amplification sanity bound for small inputs.
    let max_out = input_len.saturating_mul(2_000).max(8 * 1024 * 1024);
    assert!(
        md.len() <= max_out && html.len() <= max_out,
        "output amplification exceeded cap: input={input_len} md={} html={} cap={max_out}",
        md.len(),
        html.len()
    );
}

/// Rejects live `javascript:`, `vbscript:`, or `data:` schemes inside HTML `href="..."`
/// or Markdown `](...)` destinations regardless of ASCII casing, tabs, newlines,
/// or leading control characters.
pub fn assert_no_dangerous_live_links(md: &str, html: &str) {
    for target in extract_markdown_link_destinations(md) {
        if is_dangerous_scheme(&target) {
            panic!("unsafe live Markdown hyperlink destination leaked: {target:?}");
        }
    }
    for target in extract_html_href_targets(html) {
        if is_dangerous_scheme(target) {
            panic!("unsafe live HTML href destination leaked: {target:?}");
        }
    }
}

/// Returns `true` if `uri` normalizes (browser-style) to a dangerous executable scheme.
pub fn is_dangerous_scheme(uri: &str) -> bool {
    let cleaned: String = uri
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .skip_while(|&c| (c as u32) <= 0x20)
        .collect();
    let lower = cleaned.to_ascii_lowercase();
    for scheme in ["javascript:", "vbscript:", "data:"] {
        if lower.starts_with(scheme) {
            return true;
        }
    }
    // Also catch percent-encoded colon right after a dangerous scheme name.
    for scheme in ["javascript%3a", "vbscript%3a", "data%3a"] {
        if lower.starts_with(scheme) {
            return true;
        }
    }
    false
}

fn extract_markdown_link_destinations(md: &str) -> Vec<String> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut out = Vec::new();
    for event in Parser::new_ext(md, opts) {
        if let Event::Start(Tag::Link { dest_url, .. }) = event {
            out.push(dest_url.into_string());
        }
    }
    out
}

fn extract_html_href_targets(html: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut pos = 0;
    // Only inspect attributes inside actual unescaped HTML start tags (`<tag ...>`),
    // never literal text like `<p>&lt;link href="data:"&gt;</p>`.
    while let Some(rel_lt) = html[pos..].find('<') {
        let tag_start = pos + rel_lt;
        let rest = &html[tag_start + 1..];
        let Some(rel_gt) = rest.find('>') else {
            break;
        };
        let tag_body = &rest[..rel_gt];
        pos = tag_start + 1 + rel_gt + 1;
        // Skip closing tags, comments, and declarations.
        if tag_body.starts_with('/') || tag_body.starts_with('!') || tag_body.starts_with('?') {
            continue;
        }
        let bytes = tag_body.as_bytes();
        let mut i = 0;
        while i + 5 <= bytes.len() {
            let preceded_by_ws = i > 0 && bytes[i - 1].is_ascii_whitespace();
            if preceded_by_ws && bytes[i..i + 5].eq_ignore_ascii_case(b"href=") {
                let after = &tag_body[i + 5..];
                if let Some(qrest) = after.strip_prefix('"') {
                    if let Some(end) = qrest.find('"') {
                        out.push(&qrest[..end]);
                        i += 6 + end;
                        continue;
                    }
                } else if let Some(qrest) = after.strip_prefix('\'') {
                    if let Some(end) = qrest.find('\'') {
                        out.push(&qrest[..end]);
                        i += 6 + end;
                        continue;
                    }
                } else {
                    let end = after
                        .find(|c: char| c.is_whitespace() || c == '>')
                        .unwrap_or(after.len());
                    if end > 0 {
                        out.push(&after[..end]);
                    }
                    i += 5 + end;
                    continue;
                }
            }
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catches_real_dangerous_markdown_links() {
        let cases = [
            "[click](javascript:alert(1))",
            "[**repo**](vbscript:foo)",
            "[click][1]\n\n[1]: data:text/html,x",
            "<javascript:alert(1)>",
            "[click](&#x6a;avascript:alert(1))",
            "| h |\n|---|\n| [x](javascript:alert(1)) |",
        ];
        for md in cases {
            let caught = std::panic::catch_unwind(|| assert_no_dangerous_live_links(md, ""));
            assert!(caught.is_err(), "expected panic for dangerous link: {md:?}");
        }
    }

    #[test]
    fn ignores_non_link_syntax_and_safe_links() {
        let cases = [
            "](javascript:alert(1))",
            "`[x](javascript:alert(1))`",
            "```md\n[x](javascript:alert(1))\n```",
            "\\[x\\](javascript:alert(1))",
            "[ok](https://example.com)",
        ];
        for md in cases {
            assert_no_dangerous_live_links(md, "");
        }
    }
}
