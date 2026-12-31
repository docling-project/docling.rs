//! CSV backend.
//!
//! Mirrors `docling.backend.csv_backend.CsvDocumentBackend`: sniff the delimiter
//! among `, ; \t | :` from the first line (falling back to comma), parse the
//! whole file with RFC-4180 quote handling, and emit one table whose width is
//! the widest row (ragged rows are padded). Row 0 is the header.

use std::borrow::Cow;

use csv::ReaderBuilder;
use docling_core::{DoclingDocument, Node, Table, TableCell};

use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

pub struct CsvBackend;

impl DeclarativeBackend for CsvBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let text = universal_newlines(source.text()?);
        let text: &str = &text;
        // A `sep=` hint is not limited to the sniffed candidates
        // (docling#5285). The `csv` crate splits on a byte, so a non-ASCII
        // separator stands in as the unit separator U+001F — a control
        // character, never a valid hint itself — when the text holds none.
        let swapped: String;
        let (text, delimiter) = match excel_sep_line(text) {
            Some((sep, rest)) => match u8::try_from(sep) {
                Ok(b) if sep.is_ascii() => (rest, b),
                _ if !rest.contains('\u{1f}') => {
                    swapped = rest.replace(sep, "\u{1f}");
                    (swapped.as_str(), 0x1f)
                }
                _ => {
                    return Err(ConversionError::Parse(format!(
                        "csv: cannot convert csv with delimiter {sep}"
                    )))
                }
            },
            None => (text, detect_delimiter(text)),
        };
        // docling reads with `csv.reader(strict=True)` and, since 2.129
        // (docling#4260), turns its `csv.Error` into a load error rather
        // than letting it escape: a closing quote followed by anything but
        // the delimiter or a line end, or a quote still open at EOF. The
        // `csv` crate is lenient about both, so they are checked up front.
        check_strict_quoting(text, delimiter)
            .map_err(|e| ConversionError::Parse(format!("csv: malformed quoting — {e}")))?;

        let mut reader = ReaderBuilder::new()
            .delimiter(delimiter)
            .has_headers(false)
            .flexible(true)
            .from_reader(text.as_bytes());

        let mut rows: Vec<Vec<String>> = Vec::new();
        for record in reader.records() {
            let record = record.map_err(|e| ConversionError::with_source("csv", e))?;
            // Cell escaping (newlines, pipes) happens centrally in the serializer.
            rows.push(record.iter().map(str::to_string).collect());
        }

        let mut doc = DoclingDocument::new(&source.name);
        if !rows.is_empty() {
            let num_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
            // A ragged file's short rows hold only the cells they have, as
            // docling adds a `TableCell` per value read (its grid fills the
            // rest); the text grid is padded for the serializers.
            let cells = rows.iter().any(|r| r.len() != num_cols).then(|| {
                rows.iter()
                    .enumerate()
                    .flat_map(|(r, row)| {
                        row.iter().enumerate().map(move |(c, text)| TableCell {
                            text: text.clone(),
                            bbox: None,
                            start_row: r,
                            start_col: c,
                            row_span: 1,
                            col_span: 1,
                            column_header: r == 0,
                            row_header: false,
                            row_section: false,
                        })
                    })
                    .collect()
            });
            for row in &mut rows {
                row.resize(num_cols, String::new());
            }
            doc.push(Node::Table(Table {
                exact_cell_boxes: None,
                cell_anchors: Vec::new(),
                footnotes: Vec::new(),
                footnotes_as_runs: false,
                rows,
                location: None,
                structure: None,
                cell_blocks: None,
                cells,
                caption: None,
                caption_parent: Default::default(),
                caption_location: None,
                document_index: false,
            }));
        }
        Ok(doc)
    }
}

/// CR LF and a lone CR read as LF, as docling's `decode_text` hands the file to
/// `csv.reader` (Python's universal newlines). A line break inside a quoted
/// field is then the same character whichever system wrote the file (#1613) —
/// the `csv` crate returns the field's own bytes, so a Windows break left a CR
/// in the cell of every export — and the first line, which the `sep=` hint and
/// the delimiter sniffing read, ends where a lone CR ends it.
fn universal_newlines(text: Cow<'_, str>) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        text
    }
}

/// Python `csv`'s strict-mode errors: `'<delimiter>' expected after '"'`
/// when a quoted field's closing quote is followed by anything other than
/// the delimiter, a line end or EOF (`""` inside the field is an escaped
/// quote), and `unexpected end of data` when EOF arrives inside a quoted
/// field. A quote inside an *unquoted* field is ordinary text, as in Python.
fn check_strict_quoting(text: &str, delimiter: u8) -> Result<(), String> {
    let d = delimiter as char;
    let mut chars = text.chars().peekable();
    let mut field_start = true;
    let mut line = 1usize;
    while let Some(c) = chars.next() {
        if field_start && c == '"' {
            // Inside a quoted field.
            loop {
                match chars.next() {
                    None => {
                        return Err(format!(
                            "unexpected end of data in a quoted field (line {line})"
                        ))
                    }
                    Some('"') => match chars.peek() {
                        Some('"') => {
                            chars.next();
                        }
                        Some(&n) if n == d => {
                            chars.next();
                            field_start = true;
                            break;
                        }
                        Some('\n') | Some('\r') | None => {
                            field_start = true;
                            break;
                        }
                        Some(n) => {
                            return Err(format!(
                                "'{d}' expected after '\"' (line {line}), found {n:?}"
                            ))
                        }
                    },
                    Some('\n') => line += 1,
                    Some(_) => {}
                }
            }
            continue;
        }
        if c == '\n' {
            line += 1;
        }
        field_start = c == d || c == '\n' || c == '\r';
    }
    Ok(())
}

/// The delimiters docling accepts (`_DELIMITERS`).
const DELIMITERS: [u8; 5] = *b",;\t|:";

/// Excel's `sep=<char>` line (docling#5200): when the first non-blank line
/// is `sep=` (in any letter case) plus one character — then only spaces or
/// tabs (docling#5285's `sep=(.)[ \t]*`) — that character is the delimiter
/// and the line is no row. A letter, a digit, the quote or a control
/// character other than the tab names no separator: the line is a row — Excel writes it for files whose values hold the
/// delimiter the sniffer would pick (decimal commas in a `;` file). Returns
/// the delimiter and the text after the line, from which the strict-quoting
/// check and the reader start.
fn excel_sep_line(text: &str) -> Option<(char, &str)> {
    let mut rest = text;
    loop {
        let end = rest.find('\n').map_or(rest.len(), |i| i + 1);
        let line = &rest[..end];
        let body = line.trim_end_matches(['\r', '\n']);
        // Python's `readline` splits a lone `\r` too; a blank line is any of
        // `\n`, `\r\n`, `\r` — skipped, as docling's sniffing loop does.
        if body.is_empty() && !line.is_empty() {
            rest = &rest[end..];
            continue;
        }
        // In any letter case (docling#5261, #1186: `SEP=;`, `Sep=;`).
        let mut chars = body
            .get(..4)
            .filter(|p| p.eq_ignore_ascii_case("sep="))
            .map(|_| &body[4..])?
            .chars();
        let sep = chars.next()?;
        if !chars.all(|c| matches!(c, ' ' | '\t')) {
            return None;
        }
        // Python's `isalnum()` / `isprintable()` (a separator is a visible
        // character or a space, or the tab).
        let printable = sep == '\t' || sep == ' ' || !(sep.is_control() || sep.is_whitespace());
        if sep.is_alphanumeric() || sep == '"' || !printable {
            return None;
        }
        return Some((sep, &rest[end..]));
    }
}

/// Sniff the delimiter from the first line: the candidate (`, ; \t | :`) that
/// occurs most often wins. When the first line carries none — a quoted field
/// spanning several lines cuts it mid-quote (docling#3985, 2.123) — retry
/// over the first 4 KiB, which closes the quote; comma remains the default
/// when nothing matches at all. The first line stays authoritative otherwise:
/// widening the sample unconditionally would change the delimiter picked for
/// ragged files.
fn detect_delimiter(text: &str) -> u8 {
    const CANDIDATES: [u8; 5] = DELIMITERS;
    let count_best = |sample: &[u8]| {
        let mut best = b',';
        let mut best_count = 0usize;
        for &c in &CANDIDATES {
            let n = sample.iter().filter(|&&b| b == c).count();
            if n > best_count {
                best_count = n;
                best = c;
            }
        }
        (best, best_count)
    };
    let first = text.lines().next().unwrap_or("");
    // docling#4896: a header holding several candidates — a comma inside a
    // semicolon file's `Weight (kg, net)`, the `:` of a comma file's
    // `Time (hh:mm:ss)` — is read by the occurrences outside brackets, where
    // a column name rarely splits; only a header with none there falls back
    // to every occurrence.
    let header = outside_brackets(first);
    match count_best(&header) {
        (best, n) if n > 0 => rows_confirm(text, &header, best),
        _ => match count_best(first.as_bytes()) {
            (best, n) if n > 0 => best,
            _ => {
                let bytes = text.as_bytes();
                count_best(&bytes[..bytes.len().min(4096)]).0
            }
        },
    }
}

/// The header's most frequent candidate `best`, unless the rows below it
/// disprove it (#1579): a typed header such as `Tool:Text,Place:Text` holds
/// more colons than commas, but the colon is on none of the data rows while
/// the comma is on every one. docling's sniffer sees the same thing — it
/// re-sniffs a sample when the first line holds several candidates — and
/// splits on the comma. The switch is deliberately narrow: only when `best`
/// occurs (outside quotes) on no sampled data row and another candidate of
/// the header occurs on all of them. A file whose rows are ragged or carry
/// both keeps the first line's choice, which the other rules here were
/// measured against (docling#4896). As in docling, the rows never switch a
/// file *to* `:` — times and URLs put one on every row of a comma file.
fn rows_confirm(text: &str, header: &[u8], best: u8) -> u8 {
    let others: Vec<u8> = DELIMITERS
        .iter()
        .copied()
        .filter(|&c| c != best && c != b':' && header.contains(&c))
        .collect();
    if others.is_empty() {
        return best;
    }
    let rows = data_row_counts(text);
    if rows.is_empty() || rows.iter().any(|counts| counts[slot(best)] > 0) {
        return best;
    }
    others
        .into_iter()
        .filter(|&c| rows.iter().all(|counts| counts[slot(c)] > 0))
        .max_by_key(|&c| header.iter().filter(|&&b| b == c).count())
        .unwrap_or(best)
}

/// The index of candidate `c` in [`DELIMITERS`].
fn slot(c: u8) -> usize {
    DELIMITERS.iter().position(|&d| d == c).unwrap_or(0)
}

/// Per data record of the first 4 KiB (the header record skipped, a record
/// the sample cuts off dropped, blank lines ignored): how often each
/// candidate occurs outside double quotes. Records end at a line break
/// outside quotes, so a quoted field spanning lines stays one record.
fn data_row_counts(text: &str) -> Vec<[usize; 5]> {
    let bytes = text.as_bytes();
    let truncated = bytes.len() > 4096;
    let sample = &bytes[..bytes.len().min(4096)];
    let mut rows = Vec::new();
    let mut counts = [0usize; 5];
    let mut in_quotes = false;
    let mut blank = true;
    let mut header_done = false;
    for &b in sample {
        match b {
            b'"' => {
                in_quotes = !in_quotes;
                blank = false;
            }
            b'\n' | b'\r' if !in_quotes => {
                if !blank {
                    if header_done {
                        rows.push(counts);
                    }
                    header_done = true;
                }
                counts = [0; 5];
                blank = true;
            }
            _ => {
                if !in_quotes {
                    if let Some(i) = DELIMITERS.iter().position(|&d| d == b) {
                        counts[i] += 1;
                    }
                }
                if !b.is_ascii_whitespace() {
                    blank = false;
                }
            }
        }
    }
    if !blank && header_done && !truncated && !in_quotes {
        rows.push(counts);
    }
    rows
}

/// `line`'s bytes outside `()`, `[]` and `{}` — docling's
/// `_count_outside_brackets` (an unbalanced closer is ignored).
fn outside_brackets(line: &str) -> Vec<u8> {
    let mut depth = 0usize;
    let mut out = Vec::with_capacity(line.len());
    for b in line.bytes() {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(b),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    fn convert(bytes: &[u8]) -> DoclingDocument {
        let src = SourceDocument::from_bytes("data", InputFormat::Csv, bytes.to_vec());
        CsvBackend.convert(&src).unwrap()
    }

    /// docling#4896's cases (`test_header_with_second_delimiter_uses_following_rows`):
    /// a header holding two candidate delimiters — a comma inside a
    /// semicolon file's column name, a `:` in `Time (hh:mm)` of a ragged
    /// comma file — still splits on the file's delimiter, and the quoting
    /// (`'n/a'`, an unclosed `'90s music`) stays literal.
    /// #1579: a header typing its columns (`Tool:Text`) holds more colons
    /// than commas; the rows hold only commas, so the file splits on them —
    /// as docling 2.159 does. A title line `Table 1: …` over a comma table,
    /// with no second candidate in it, is left to the first-line rule.
    #[test]
    fn typed_header_colons_yield_to_the_rows_delimiter() {
        let text = "Tool:Text,Place:Text,Count:Integer\nNeedle,Workshop,12\nThread,Store,3\n";
        assert_eq!(detect_delimiter(text), b',');
        // CRLF, a quoted field spanning lines, a trailing record without a
        // line break.
        let crlf = "Tool:Text;Place:Text;Note:Text\r\nA;B;\"x\r\ny\"\r\nC;D;E";
        assert_eq!(detect_delimiter(crlf), b';');
        // A colon on the rows keeps the header's choice.
        assert_eq!(detect_delimiter("a:b:c,d\n1:2:3,4\n"), b':');
        // A colon file whose header carries a comma is not switched by rows
        // without one.
        assert_eq!(detect_delimiter("a:b:c,d\n1:2:3\n"), b':');
        // The rows never switch a file to `:`.
        assert_eq!(detect_delimiter("a,b,c:d\n10:30\n"), b',');
    }

    #[test]
    fn header_with_a_second_delimiter_splits_on_the_files_one() {
        for (payload, expected) in [
            (
                "Product;Weight (kg, net);Price\nApple;0,2;1,50\nPear;0,35;2\n",
                &[
                    "Product",
                    "Weight (kg, net)",
                    "Price",
                    "Apple",
                    "0,2",
                    "1,50",
                    "Pear",
                    "0,35",
                    "2",
                ][..],
            ),
            (
                "Product,Weight (kg; net),Price\nApple,0.2,1.50\nPear,0.35,2\n",
                &[
                    "Product",
                    "Weight (kg; net)",
                    "Price",
                    "Apple",
                    "0.2",
                    "1.50",
                    "Pear",
                    "0.35",
                    "2",
                ][..],
            ),
            (
                "Date,Time (hh:mm),Value,Note\n2024-01-01,10:30,5,a\n2024-01-02,11:45,6\n",
                &[
                    "Date",
                    "Time (hh:mm)",
                    "Value",
                    "Note",
                    "2024-01-01",
                    "10:30",
                    "5",
                    "a",
                    "2024-01-02",
                    "11:45",
                    "6",
                ][..],
            ),
            (
                "id,ratio (a;b),x,y\n1,2;3,4,5\n2,6;7,8\n",
                &[
                    "id",
                    "ratio (a;b)",
                    "x",
                    "y",
                    "1",
                    "2;3",
                    "4",
                    "5",
                    "2",
                    "6;7",
                    "8",
                ][..],
            ),
            (
                "id,ratio (a;b),x,y\n1,0.5,2,3\n2,0.7,4\n",
                &[
                    "id",
                    "ratio (a;b)",
                    "x",
                    "y",
                    "1",
                    "0.5",
                    "2",
                    "3",
                    "2",
                    "0.7",
                    "4",
                ][..],
            ),
            (
                "Time (hh:mm:ss),Value\n10:30:00,5\n11:45:00\n",
                &["Time (hh:mm:ss)", "Value", "10:30:00", "5", "11:45:00"][..],
            ),
            (
                "Time (hh:mm),Value\n10:30,5\n11:45\n",
                &["Time (hh:mm)", "Value", "10:30", "5", "11:45"][..],
            ),
            (
                "Name,Time hh:mm:ss,Value\nA,10:30:00,5\nB,11:45:00\n",
                &[
                    "Name",
                    "Time hh:mm:ss",
                    "Value",
                    "A",
                    "10:30:00",
                    "5",
                    "B",
                    "11:45:00",
                ][..],
            ),
            (
                "Start: time,Value\n10:30,5\n11:45\n",
                &["Start: time", "Value", "10:30", "5", "11:45"][..],
            ),
            (
                "Date,Time (hh:mm),Note\n2024-01-01,10:30,'n/a'\n2024-01-02,11:45,'90s music\n",
                &[
                    "Date",
                    "Time (hh:mm)",
                    "Note",
                    "2024-01-01",
                    "10:30",
                    "'n/a'",
                    "2024-01-02",
                    "11:45",
                    "'90s music",
                ][..],
            ),
            (
                "id,ratio (a;b),Note\n1,0.5,'n/a'\n2,0.7,'90s music\n",
                &[
                    "id",
                    "ratio (a;b)",
                    "Note",
                    "1",
                    "0.5",
                    "'n/a'",
                    "2",
                    "0.7",
                    "'90s music",
                ][..],
            ),
            (
                "Date,Time (hh:mm),Note\n2024-01-01,10:30,'tbd'\n2024-01-02,11:45,'tbd'\n",
                &[
                    "Date",
                    "Time (hh:mm)",
                    "Note",
                    "2024-01-01",
                    "10:30",
                    "'tbd'",
                    "2024-01-02",
                    "11:45",
                    "'tbd'",
                ][..],
            ),
            (
                "Product;Weight (kg, net);Note\nApple;0,2;'n/a'\nPear;0,35;'90s music\n",
                &[
                    "Product",
                    "Weight (kg, net)",
                    "Note",
                    "Apple",
                    "0,2",
                    "'n/a'",
                    "Pear",
                    "0,35",
                    "'90s music",
                ][..],
            ),
            (
                "Product;Weight (kg, net);Note\nApple;0,2;'tbd'\nPear;0,35;'tbd'\n",
                &[
                    "Product",
                    "Weight (kg, net)",
                    "Note",
                    "Apple",
                    "0,2",
                    "'tbd'",
                    "Pear",
                    "0,35",
                    "'tbd'",
                ][..],
            ),
            (
                "Tool:Text,Place:Text,Count:Integer\nNeedle,Workshop,12\nThread,Store,3\n",
                &[
                    "Tool:Text",
                    "Place:Text",
                    "Count:Integer",
                    "Needle",
                    "Workshop",
                    "12",
                    "Thread",
                    "Store",
                    "3",
                ][..],
            ),
            (
                "Product;Weight (kg, net);Note\nApple;0,2;\"a; b\"\nPear;0,35;c\n",
                &[
                    "Product",
                    "Weight (kg, net)",
                    "Note",
                    "Apple",
                    "0,2",
                    "a; b",
                    "Pear",
                    "0,35",
                    "c",
                ][..],
            ),
        ] {
            let json = convert(payload.as_bytes()).export_to_json_value();
            let cells: Vec<&str> = json["tables"][0]["data"]["table_cells"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["text"].as_str().unwrap())
                .collect();
            assert_eq!(cells, expected, "{payload:?}");
        }
    }

    #[test]
    fn converts_csv_to_table() {
        let doc = convert(b"name,age\nAlice,30\nBob,25\n");
        assert_eq!(
            doc.export_to_markdown(),
            "| name   |   age |\n|--------|-------|\n| Alice  |    30 |\n| Bob    |    25 |\n"
        );
    }

    /// docling#4260 (2.129): Python's strict reader rejects a closing quote
    /// followed by text and a quote left open at EOF; both are load errors
    /// here too, while an escaped quote and a quote inside an unquoted field
    /// still read.
    #[test]
    fn malformed_quoting_is_a_load_error() {
        let bad = |s: &str| {
            let src = SourceDocument::from_bytes("t.csv", InputFormat::Csv, s.as_bytes().to_vec());
            CsvBackend.convert(&src).is_err()
        };
        assert!(bad("a,\"b\"c,d\n"));
        assert!(bad("a,\"open\n"));
        assert!(!bad("a,\"x \"\"y\"\" z\",c\n"));
        assert!(!bad("a,b\"c,d\n"));
        assert!(!bad("\"a\",\"b\"\n\"c\",\"d\""));
    }

    #[test]
    fn handles_quoted_comma() {
        // The quoted field keeps its embedded comma instead of splitting.
        let doc = convert(b"a,b\n1,\"Lozano, Dr\"\n");
        let Node::Table(table) = &doc.nodes()[0] else {
            panic!("expected a table");
        };
        assert_eq!(
            table.rows[1],
            vec!["1".to_string(), "Lozano, Dr".to_string()]
        );
    }

    /// docling#5200 (`test_excel_sep_line_sets_the_delimiter`, #1026): a
    /// first line `sep=<char>` names the delimiter and is not a row — LF,
    /// CRLF, a tab, and behind a UTF-8 BOM.
    #[test]
    fn excel_sep_line_sets_the_delimiter() {
        for (csv, want) in [
            (
                "sep=;\nName;Price\nApple;1,50\n",
                ["Name", "Price", "Apple", "1,50"],
            ),
            (
                "sep=,\r\nName,Price\r\nApple,1.50\r\n",
                ["Name", "Price", "Apple", "1.50"],
            ),
            (
                "sep=\t\nName\tPrice\nApple\t1.50\n",
                ["Name", "Price", "Apple", "1.50"],
            ),
            (
                "\u{feff}sep=|\nName|Price\nApple|1.50\n",
                ["Name", "Price", "Apple", "1.50"],
            ),
            (
                "\n\nsep=;\nName;Price\nApple;1,50\n",
                ["Name", "Price", "Apple", "1,50"],
            ),
            // docling#5261 (#1186): in any letter case.
            (
                "SEP=;\nName;Price\nApple;1,50\n",
                ["Name", "Price", "Apple", "1,50"],
            ),
            (
                "Sep=;\nName;Price\nApple;1,50\n",
                ["Name", "Price", "Apple", "1,50"],
            ),
            (
                "\u{feff}SEP=|\nName|Price\nApple|1.50\n",
                ["Name", "Price", "Apple", "1.50"],
            ),
        ] {
            let doc = convert(csv.as_bytes());
            let Node::Table(t) = &doc.nodes()[0] else {
                panic!("no table for {csv:?}");
            };
            let cells: Vec<&str> = t.rows.iter().flatten().map(String::as_str).collect();
            assert_eq!(cells, want, "{csv:?}");
        }
    }

    /// The quoting check starts after the `sep=` line, and a `sep=` that is
    /// not exactly one character is an ordinary row. docling#5285 (#1303):
    /// any non-alphanumeric printable character (or tab) is a hint, with
    /// trailing blanks allowed, a non-ASCII one included; a letter, a digit,
    /// the quote or a control character makes the line a data row.
    #[test]
    fn excel_sep_line_edges() {
        let doc = convert(b"sep=;\n\"a;b\";c\n1;2\n");
        let Node::Table(t) = &doc.nodes()[0] else {
            panic!()
        };
        assert_eq!(t.rows[0], ["a;b", "c"]);
        let doc = convert(b"sep=;;\nx;y\n");
        let Node::Table(t) = &doc.nodes()[0] else {
            panic!()
        };
        assert_eq!(t.rows[0], ["sep=", "", ""]);
        let rows = |csv: &str| -> Vec<Vec<String>> {
            let doc = convert(csv.as_bytes());
            let Node::Table(t) = &doc.nodes()[0] else {
                panic!("{csv:?}")
            };
            t.rows.clone()
        };
        assert_eq!(rows("sep=#\na#b\n"), [["a", "b"]]);
        assert_eq!(rows("sep=; \t\r\na;b\r\n"), [["a", "b"]]);
        assert_eq!(rows("sep=§\nä§b\n1§2\n"), [["ä", "b"], ["1", "2"]]);
        // Not hints: a letter, a digit, the quote — the line is a row.
        assert_eq!(rows("sep=x\na,b\n")[0][0], "sep=x");
        assert_eq!(rows("sep=1\na,b\n")[1], ["a", "b"]);
        assert_eq!(rows("sep=\"\na,b\n").len(), 2);
    }

    /// #1613: a line break inside a quoted field is LF whichever way the file
    /// writes it, so no export of the cell holds a CR; record ends are
    /// unaffected.
    #[test]
    fn a_line_break_in_a_field_is_lf() {
        for eol in ["\r\n", "\r", "\n"] {
            let csv = format!(
                "Name,\"Street{eol}address\"{eol}Anna,\"12 Long Street{eol}{eol}Second floor\"{eol}"
            );
            let doc = convert(csv.as_bytes());
            let json: serde_json::Value = doc.export_to_json_value();
            let cells: Vec<&str> = json["tables"][0]["data"]["table_cells"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["text"].as_str().unwrap())
                .collect();
            assert_eq!(
                cells,
                [
                    "Name",
                    "Street\naddress",
                    "Anna",
                    "12 Long Street\n\nSecond floor"
                ],
                "{eol:?}"
            );
            for out in [
                doc.export_to_markdown(),
                doc.export_to_html(),
                doc.export_to_latex(),
                doc.export_to_doclang(),
            ] {
                assert!(!out.contains('\r'), "{eol:?}: {out:?}");
            }
        }
    }

    /// A file whose lines end in a lone CR (classic Mac OS): its first line is
    /// the header, not the whole file, so the `sep=` hint is seen and the
    /// delimiter is the header's.
    #[test]
    fn a_lone_cr_ends_the_first_line() {
        let rows = |csv: &str| -> Vec<Vec<String>> {
            let doc = convert(csv.as_bytes());
            let Node::Table(t) = &doc.nodes()[0] else {
                panic!("{csv:?}")
            };
            t.rows.clone()
        };
        assert_eq!(
            rows("sep=;\rName;Price\rApple;1,50\r"),
            [["Name", "Price"], ["Apple", "1,50"]]
        );
        assert_eq!(
            rows("Name;Tags\rApple;a,b,c,d\rPear;e,f,g\r"),
            [["Name", "Tags"], ["Apple", "a,b,c,d"], ["Pear", "e,f,g"]]
        );
    }

    #[test]
    fn sniffs_semicolon_delimiter() {
        let doc = convert(b"a;b;c\n1;2;3\n");
        let Node::Table(table) = &doc.nodes()[0] else {
            panic!("expected a table");
        };
        assert_eq!(table.rows[0], vec!["a", "b", "c"]);
    }
}
