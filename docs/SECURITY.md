# Security notes

docling.rs converts **untrusted documents** (PDF, DOCX, XLSX, PPTX, HTML,
EPUB, images, audio, …). The parsers are the primary attack surface: a
document is adversarial input, and a converter must fail gracefully rather
than crash the process or reach out to the network unexpectedly. This note
records the hardening in place, how to deploy the servers safely, and the
known residual items.

## Threat model

- **In scope:** a crafted document must not cause remote code execution,
  out-of-process crashes (uncatchable aborts — allocation failure, stack
  overflow), unbounded memory/CPU (DoS), server-side request forgery (SSRF),
  local-file disclosure, or path traversal.
- **Out of scope / operational:** an attacker who can already write to the
  process working directory or set its environment (they can plant a
  malicious `.models/*.onnx` (or, under the `pdfium` feature, a `.pdfium/lib`) that the loader would pick up —
  run with a fixed, non-writable CWD and absolute `DOCLING_*` model paths).
  The `web-browser` feature runs system Chromium **unsandboxed** on the input
  HTML and is off by default; enable it only for content you accept that risk
  for.

### Denial-of-service reports: scope and scoring

Which resource-exhaustion reports count as vulnerabilities, following
docling's policy (docling#5475). A converter is built to take untrusted
documents in its **default configuration**; running it in isolated workers
with memory and CPU-time limits (see
[`docling-serve`](#docling-serve-http-conversion-api) below) is defence
in depth, not a substitute for the limits inside docling.rs.

**In scope** — all three hold:

- a small, attacker-controlled value or structure makes the conversion use
  memory or CPU out of proportion to the input's size: a decompression bomb;
  a declared span, repeat count, table or sheet size, image or page size used
  as an allocation size; nesting that drives recursion; a super-linear
  algorithm;
- it happens in the default configuration;
- the limits on by default do not stop it. These are the ones in
  [Hardening in place](#hardening-in-place) at their defaults — among them
  `DOCLING_RS_OOXML_MAX_MEMBER_MB` / `_MAX_TOTAL_MB` / `_MAX_MEMBERS`, the
  `DOCLING_RS_ZIP_MAX_*` archive limits, `DOCLING_RS_MAX_PART_BYTES`,
  `DOCLING_RS_MAX_IMAGE_PIXELS`, `DOCLING_RS_MAX_RENDER_PIXELS`,
  `DOCLING_RS_PDF_MAX_STREAM_MB` / `_MAX_CONTENT_MB` / `_MAX_PAGE_OPS`,
  `DOCLING_RS_MAX_IMAGE_BYTES`, `DOCLING_RS_MAX_XML_DEPTH`,
  `DOCLING_RS_MAX_HTML_DEPTH`, `DOCLING_RS_SHEET_MAX_CELLS`,
  `DOCLING_RS_ODS_MAX_REPEATED_CELLS` and `DOCLING_RS_MAX_TABLE_CELLS` /
  `DOCLING_RS_MAX_TOTAL_TABLE_CELLS`, plus serve's request bounds.

A limit that is off unless the operator sets it — a page range, a document
timeout, `DOCLING_RS_MAX_IMAGES` / `DOCLING_RS_MAX_IMAGE_TOTAL_MB`,
`DOCLING_RS_CUDA_MEM_LIMIT_MB` — does not take a default-configuration
report out of scope. A document timeout is checked between pages and
pipeline stages, so one page or one model run that never ends stays in scope
with a timeout set.

**Out of scope:**

- cost that grows linearly with the bytes the attacker sends (a large ZIP
  central directory, a long text);
- resource use within the default limits, or within the limits the operator
  set;
- behaviour that needs an opt-in this page marks as risky — the
  `web-browser` feature, `image_sources=remote` / `fetch_images`, the
  `pdfium` feature, raised limits. Such a report is accepted at low
  severity at most;
- a bug in a dependency that docling.rs does not make reachable, or whose
  fix its version pins do not block — report it to that project;
- an attacker who already controls the process's working directory,
  environment, model files or installed binaries (above).

**Scoring:** CVSS 3.1 with `UI:R`, since a user or a service has to convert
the file. Unbounded memory or CPU use in the default configuration is usually
`AV:N/AC:L/PR:N/UI:R/S:U/C:N/I:N/A:H` — 6.5 (Medium); a bounded case, or one
that needs an opt-in, takes `A:L`, `AC:H` or both. A separate third-party
vulnerability is not chained into the score.

### Reporting a vulnerability

Do not open a public issue, discussion or pull request for a security
problem. Report it privately through GitHub's **Report a vulnerability**
button on the repository's
[Security tab](https://github.com/docling-project/docling.rs/security)
(the policy is [`.github/SECURITY.md`](../.github/SECURITY.md)), with the
input or the steps that trigger it, the version, and the surface (library,
CLI, serve, MCP, a binding).

## Hardening in place

Resource limits that turn a crafted document from a process abort into a
recoverable error or a skipped part. Every one is overridable by environment
variable (or server flag) for the rare legitimate outlier; `docs/env-vars.csv`
is the registry of every variable the code reads, and
`crates/docling/tests/security_doc.rs` fails when a limit, subprocess,
secret or network variable is missing from this page.

| Surface | Guard (default) | On exceed | Override |
|---------|-----------------|-----------|----------|
| Standalone image decode (`convert_image`, METS) | ONNX-free decode with `image::Limits`: 30000 px per side, 256 MiB allocation — a few-KB image declaring 60000×60000 no longer allocates ~10 GB; a METS hOCR page size is held to the same cap (#1147) | an image input fails with an error; a METS page is left out (`PartialSuccess`, one page error) and the other pages convert | `DOCLING_RS_MAX_IMAGE_PIXELS` |
| Rendered PDF page bitmap | 15000 px per side — a few-hundred-byte PDF declaring a huge `MediaBox` would otherwise ask for a multi-GB bitmap | the page fails with an error before anything is allocated | `DOCLING_RS_MAX_RENDER_PIXELS` |
| PDF streams and page content (the text parser, which every PDF goes through) | a stream decodes to at most 512 MiB — image samples, font programs, the object and cross-reference streams read at load — and a page's content streams together, or one Form XObject, to 128 MiB (content is parsed into operators, several times its size); a page runs at most 10 000 000 operators through 200 000 Form XObject invocations and keeps 2 000 000 glyphs; a form that invokes itself is run once; a `/W` width range is walked to CID 65 535 and a ToUnicode CMap defines at most 131 072 entries. Before these a kilobyte of Flate, a `/W [0 4294967295 500]`, a thousand `bfrange`s or eight levels of forms each drawing the next ten times ran until memory or patience ran out — inside one page, where `document_timeout` is not looked at | the stream is not read, or the page keeps the text read so far; one warning on stderr | `DOCLING_RS_PDF_MAX_STREAM_MB`, `DOCLING_RS_PDF_MAX_CONTENT_MB`, `DOCLING_RS_PDF_MAX_PAGE_OPS` (`0` lifts a bound) |
| Resolved images (HTML/EPUB/MHTML/JATS/DocBook/AsciiDoc/reStructuredText/Org/ODF/Markdown/email, #646) | 32 MiB per image (also the remote fetch's read cap); per document: images resolved, their total bytes, a size floor — unlimited / unlimited / 0 by default | the picture stays a placeholder, one warning per document; the conversion never fails | `DOCLING_RS_MAX_IMAGE_BYTES`, `DOCLING_RS_MAX_IMAGES`, `DOCLING_RS_MAX_IMAGE_TOTAL_MB`, `DOCLING_RS_MIN_IMAGE_BYTES` (and the `max_image_bytes` / `max_images` / `max_image_total_mb` / `min_image_bytes` options) |
| Table cells a document declares (docling-JSON `num_rows × num_cols` / `grid`, DocTags and DocLang OTSL streams — the dense grid every export materializes, #861; docling-core 2.103.1's `max_table_cells` / `max_total_table_cells`) | 1 000 000 cells per table (rows and columns bounded alone too) and 5 000 000 over all of a document's tables — a 10^6 × 10^6 `TableData` around one cell, or one OTSL row of a million tokens plus a million one-token rows, asked for 10^12 slots from a few MB | the document is **rejected** with the typed `LimitExceeded` on the error's source chain (`ConversionError::limit()`; serve answers 422) — docling-core's own load-time error; the tolerant `doctags::parse` leaves the table out instead | `DOCLING_RS_MAX_TABLE_CELLS`, `DOCLING_RS_MAX_TOTAL_TABLE_CELLS` |
| DjVu scan render (OCR fallback) | the page is rendered into a 2500 px box | never fails: the bitmap is scaled down | `DOCLING_RS_DJVU_RENDER_PX` |
| OOXML / EPUB part inflation (DOCX, PPTX, XLSX, EPUB) | 512 MiB per decompressed part (checked against the declared size, then while reading, so a lying header cannot get past it) | the part is **skipped** (never truncated, no message) and the conversion continues without it | `DOCLING_RS_MAX_PART_BYTES` |
| OOXML package size (DOCX, PPTX, XLSX; #1163, docling's `check_archive_limits` — `max_file_bytes` / `max_total_bytes` / `max_member_count`, PPTX since docling#5113) | the sizes the central directory declares: 128 MiB per member, 512 MiB over all members, 10 000 members — checked before any part is read | the document is **rejected** with the typed `LimitExceeded` naming the member and the variable (`ConversionError::limit()`; serve answers 422), as docling fails it with `ArchiveLimitError` | `DOCLING_RS_OOXML_MAX_MEMBER_MB`, `DOCLING_RS_OOXML_MAX_TOTAL_MB`, `DOCLING_RS_OOXML_MAX_MEMBERS` |
| ZIP inputs (a `.zip` given to the CLI or uploaded to serve, #557) | 10 000 entries · 256 MiB per entry · 1024 MiB in total · compression ratio 200 for an entry over 1 MiB — checked on the central directory before anything is inflated; nested ZIPs (#677) are shut by default (depth 1) and read at most 3 levels down, every level drawing on the same entry count and size budget (the nested archive's own bytes included) | the entry is skipped with its reason in the log; the other entries convert | `DOCLING_RS_ZIP_MAX_ENTRIES`, `DOCLING_RS_ZIP_MAX_ENTRY_MB`, `DOCLING_RS_ZIP_MAX_TOTAL_MB`, `DOCLING_RS_ZIP_MAX_RATIO`, `DOCLING_RS_ZIP_MAX_DEPTH` |
| Repeated part references (#1297, docling#5602) | the OOXML package limits above, now applied to EPUB too; the parts a document lists — EPUB spine entries, PPTX `sldIdLst` slides, XLSX `<sheet>`s — summed **once per listing** (a chapter listed 10 000 times is read 10 000 times) against the total | the document is **rejected** with the typed `LimitExceeded` | `DOCLING_RS_OOXML_MAX_MEMBER_MB`, `DOCLING_RS_OOXML_MAX_TOTAL_MB`, `DOCLING_RS_OOXML_MAX_MEMBERS` |
| iWork `.iwa` decompression (#1297, docling#5604) | all `.iwa` streams of a document share one decompressed budget (`max_total_bytes`, 512 MiB); one stream decompresses to at most 256 MiB; each Snappy chunk's declared size is checked before it is decoded | the document is **rejected** — past the shared budget with the typed `LimitExceeded`, past the stream ceiling with a parse error | `DOCLING_RS_OOXML_MAX_TOTAL_MB` |
| LaTeX macro expansion (#1297, docling#5610) | 50 000 expansions of `\def` / `\newcommand` macros and 2 000 000 characters of expansion per document; argument substitution is sized before it is built; custom-macro fragments nest at most 64 deep (a divergence: Python stops a self-invoking macro at its recursion limit, a native stack would overflow) | one warning; the remaining macros stay as written | `DOCLING_RS_LATEX_MAX_MACRO_EXPANSIONS`, `DOCLING_RS_LATEX_MAX_MACRO_EXPANSION_CHARS` |
| PPTX table spans (#1297, docling#5603) | `rowSpan` ≤ min(65 534, rows left), `gridSpan` ≤ min(1 000, columns left); zero, signed or non-integer spans are 1 | clamped in the JSON (the Markdown grid already clamped) | — |
| METS-GBS `.tar.gz` (#1297, docling#5606) | GNU long-name / pax header payloads 1 MiB each and 16 MiB per archive; GNU sparse members refused; regular members by the ZIP-input limits (10 000 members, 256 MiB each, 1024 MiB in all), checked on the declared size before a member is read | the document fails with an error | `DOCLING_RS_ZIP_MAX_ENTRIES`, `DOCLING_RS_ZIP_MAX_ENTRY_MB`, `DOCLING_RS_ZIP_MAX_TOTAL_MB` |
| XML element nesting (`roxmltree` recurses per level) | 512 levels, counted by an iterative scan before parsing | an OOXML / EPUB part is skipped (`docling: …; part skipped` on stderr); a standalone XML input (JATS, USPTO, XBRL, DocLang, AbiWord, SVG) fails with an error | `DOCLING_RS_MAX_XML_DEPTH` |
| HTML / EPUB DOM walk | 2000 levels, checked iteratively; a page nested deep within that is walked on a stack sized for its nesting (at most 256 MiB, touched pages only), not on the calling thread's 2 MiB | the document is emitted as flattened text instead of overflowing the recursion stack — without the item tree and the source blocks, which the conversion says (#912): a `Notice` on the document naming the variable and the effective cap, and a `partial_success` carrying the same message (the CLI's warning, serve's `X-Docling-Status` / `X-Docling-Errors`) | `DOCLING_RS_MAX_HTML_DEPTH` |
| MediaWiki input (#1301, docling#5536) | 512 MiB decompressed · 16 MiB per wikitext file · 4 Mi characters per page revision · 32 Mi tokenizer reads per input (a page past 64 reads per character is kept as plain text) · 16 MiB of rendered inline references; an export's DTD is rejected, its nesting capped at 256 and metadata fields at 8 Ki characters | the conversion fails with the limit's name | `DOCLING_RS_MEDIAWIKI_MAX_TOTAL_BYTES`, `DOCLING_RS_MEDIAWIKI_MAX_FILE_BYTES`, `DOCLING_RS_MEDIAWIKI_MAX_PAGE_CHARS`, `DOCLING_RS_MEDIAWIKI_MAX_TOTAL_TOKENIZER_WORK`, `DOCLING_RS_MEDIAWIKI_MAX_INLINE_REFERENCE_BYTES` |
| Spreadsheet sheet size (calamine allocates the dense used area) | a used area is laid out up to 10 000 000 cells — a 4 KB file with values in `A1` and `XFD1048576` asked for 17 billion; a larger XLSX one is read from its filled cells (#1591), which the same number caps, with the positions its tables hold | the sheet is skipped and the conversion says so (`partial_success`, a `Notice`); the other sheets convert | `DOCLING_RS_SHEET_MAX_CELLS` |
| Spreadsheet merges and sparse tables (#1167, docling#5483) | merges cover at most 100 000 cells per workbook and 1 000 cells outside a sheet's values; a table's empty positions beyond 4 × its content draw from a 100 000-cell workbook budget — a staircase of 4 000 values made a 4 000 000-cell table, a merge to `XFD1048576` aborted | a merge is clipped to the sheet's values (then to its top-left cell); a region past the budget is split into denser tables, every value kept, with a warning | — |
| ODS / ODF repeated rows and cells (#1172, docling#5485) | `number-rows-repeated` / `number-columns-repeated` add at most 100 000 cells to a workbook beyond those written (trailing empty repeats free; an ODT/ODP table has its own budget, and its dense grid stays within `DOCLING_RS_MAX_TABLE_CELLS`) — an 833-byte ODS asked for 1.4 GB, an 800-byte ODT for 24 GB | a repetition keeps the copies that fit, then one, with a warning; the cells written in the file are kept | `DOCLING_RS_ODS_MAX_REPEATED_CELLS` |
| Remote VLM page request (`--pipeline vlm`) | 600 s per page request (connect: 10 s) | the page fails with an error naming the cap; a timeout is not retried | `DOCLING_RS_VLM_TIMEOUT` |
| Audio sample rate (ASR) | header-declared rate clamped to 8 kHz–768 kHz, so the resampler can't be steered into an OOM-sized upsample | clamped | — |
| Encrypted Office documents (#625) | the Agile spin count is capped at the spec's 10 000 000, key/salt/block/hash sizes are checked against the spec before any hashing or allocation, and the declared plaintext size of an `EncryptedPackage` may not exceed its ciphertext (the stream itself is under the part budget above) | the document fails with "encryption header is damaged" naming the field | — |
| TableFormer matching | `median()` guards the empty slice (a crafted table row/column with zero matched cells no longer panics) | — | — |
| CUDA arena per ONNX session (#842) | unbounded by default (ONNX Runtime's); every session shrinks its arena back after each run, and under a CUDA-class provider the page-worker pool and the OCR lanes default to one session each — a 16 GB T4 serving mixed PDFs for a day otherwise filled up and every conversion failed inside ONNX Runtime | with a limit set, a run that needs more fails with ONNX Runtime's allocation error for that document; the server stays up | `DOCLING_RS_CUDA_MEM_LIMIT_MB` (MiB per session), `DOCLING_RS_CUDA_ARENA_EXTEND=same_as_requested`, `DOCLING_RS_CUDA_ARENA_SHRINK=0` (keep the arena), `DOCLING_RS_CUDA_CONV_ALGO_SEARCH`, `DOCLING_RS_CUDA_CONV_MAX_WORKSPACE`, `DOCLING_RS_CUDA_DEVICE` |

`docling-serve` adds request-level bounds:

| Guard (default) | On exceed | Override |
|-----------------|-----------|----------|
| Request body: 256 MiB (multipart uploads and JSON bodies alike) | **413** before anything converts | `--max-body-mb` |
| URL fetch response: 256 MiB | the request fails (`exceeds N bytes`) | `DOCLING_RS_MAX_FETCH_BYTES` |
| `to=images` rasterization: 100 pages per request | **400** naming the variable (narrow with `pages=A-B`) | `DOCLING_RS_MAX_RASTER_PAGES` |
| Memory admission control: the container's cgroup limit, else none; new conversions stop at 85 % of it | **503** + `Retry-After` while the process RSS is above the watermark; in-flight conversions keep running | `--max-memory-mb` / `DOCLING_RS_MAX_MEMORY_MB` (`0` disables), `DOCLING_RS_MEMORY_WATERMARK_PCT` |
| Async jobs: 16 queued or unfetched at once, results kept 600 s | **429** | `--queue-size`, `--result-ttl` |
| Idle unload (#842): off by default — the warm PDF/image pipeline (its ONNX sessions and, on a GPU, their device memory) is dropped after N seconds without a PDF/image conversion and reloaded by the next one; `/ready` reports `models: lazy` meanwhile | — (a lazy reload, ~1 s on a GPU) | `--idle-unload-secs N` / `DOCLING_RS_IDLE_UNLOAD_SECS` (`0` = never; upstream's `DOCLING_SERVE_IDLE_UNLOAD_SECONDS` too) |

What is **not** bounded: there is no global page-count or input-size cap like
Python docling's `convert(max_num_pages=…, max_file_size=…)` (both default to
unlimited there); use `--page-range` to convert a window, and the server's
`--max-body-mb` for uploads. A DOCX, PPTX or XLSX is bounded per member,
in total and in member count (above); EPUB and the other ZIP-based formats
read through the OOXML package keep the per-part cap alone, and no package
has a compression-ratio cap (a ZIP *input* does, `DOCLING_RS_ZIP_MAX_RATIO`).

### Hyperlinks in the output

A document's hyperlinks reach the Markdown, HTML, LaTeX and Pandoc exports
through `docling_core::hyperlink` (#860, docling-core 2.104's rules): a
destination whose scheme is not `http`, `https`, `ftp`, `ftps`, `sftp`,
`mailto`, `tel` or `file` — `javascript:`, `data:`, `vbscript:`, read the way
a browser reads it (leading control characters and spaces ignored, tabs and
newlines removed anywhere, any case) — is never written as a live link: the
link text stays, the destination is dropped. A live Markdown destination is
percent-escaped (whitespace, `()<>"\` and control characters) so it cannot
end the `[text](…)` early and leave its tail to be read as Markdown or raw
HTML, and an HTML `href` is attribute-escaped. The JSON export keeps the raw
`hyperlink` string, as docling's model does — a consumer rendering the JSON
applies its own policy. Markdown export also neutralizes literal CommonMark
inline links (`]\(`), block-level link reference definitions (`]\:`), and §6.5
autolinks (`\<scheme:…>`) with non-allowlisted schemes in prose, Markdown
table cells, display formulas (`Node::Formula`) and the YAML front matter —
there a value holding such a link is double-quoted with `[`, `]`, `<` as
`\x5B`, `\x5D`, `\x3C`, which a YAML parser reads back as the same string
and a front-matter-unaware renderer shows as text (a deliberate divergence
from upstream `docling-core`; non-SVG `data:image/` images, single-line code
spans, fenced code blocks, plain text, and JSON are unchanged). This pass does
not cover code blocks (`Node::Code`), raw HTML in table cells or CSV where `<`
is not escaped (e.g., `<a href="javascript:…">`), or renderer-specific
extensions such as definition lists or wikilinks.

### Hostile inputs

Hostile inputs degrade, they do not abort: block quotes and lists in
Markdown nest at most 100 deep (markdown-it's `maxNesting`, what docling's
Markdown backend runs on) and deeper structure is skipped; a docling-JSON
document's `children` references are each walked once and at most 256
levels deep, so a cycle or a fan-out graph converts like the tree it
pretends to be; an HTML page nested past `DOCLING_RS_MAX_HTML_DEPTH` is
recognized by a linear tag scan and emitted as text without ever building a
DOM (html5ever's tree builder is quadratic in nesting — 100 000 nested `<div>`
took 37 s); an ODS sheet's regions are found by visiting its cells, not the
box they span; OOXML parts inflate to at most `DOCLING_RS_MAX_PART_BYTES`;
a redirect on a `--fetch-images` download is checked against the
private-address block-list at every hop; and a PDF page whose declared size
would rasterize past `DOCLING_RS_MAX_RENDER_PIXELS` (15000 px/side, ~5000 pt —
above any real page, A0 at the pipeline's 3x supersample is ~10110 px) is
rejected before the renderer or the `image` crate tries to allocate the
multi-gigabyte bitmap, which a few-hundred-byte crafted `MediaBox` otherwise
forces (the `image` crate *panics* rather than erroring when that allocation
fails).

An XBRL instance's taxonomy references (`xbrl_taxonomy`, `--xbrl-taxonomy`)
read only files inside the taxonomy directory (#1192): `\` counts as a
separator, a root, drive or UNC prefix and any `..` are refused, and the
canonical path — symlinks resolved — must lie under the canonical directory,
on every platform (a lexical, `/`-only check let `C:/…` and `..\..\…`
escape it on Windows). Remote references read only from the taxonomy
packages (`.zip`) in that directory; nothing is fetched.

**URL sources in the Python package.** `DocumentConverter().convert(url)`,
`convert_all`, `convert_archive` and the MarkItDown facade's `convert_uri`
download through the engine's fetcher (`docling::fetch`), under the rules
the CLI and the servers fetch by: an address that resolves to a private,
loopback or link-local network is refused — at connect time, on every
redirect hop (five at most) — the body is capped at 256 MiB
(`DOCLING_RS_MAX_FETCH_BYTES`), and the connect and the transfer time out
(10 s / 300 s). `DOCLING_RS_ALLOW_PRIVATE_IP_FETCH=1` lifts the address
block for local development. An application that passes a user's URL to
`convert()` is therefore not a way into its own network. (These calls used
`urllib.request.urlopen` — no address check, no timeout, no size limit.)
The facade's `requests_session`, when given, is the caller's own HTTP
client and policy.

### Downloaded assets

The models, pdfium and the s390x ONNX Runtime come from this repository's
`models-v*` GitHub release, and two of them are shared libraries the process
loads. Every downloader (`scripts/install/download_dependencies.sh` / `.bat`,
the Python `download_models()`) verifies each asset it fetches from the
release against the release's `SHA256SUMS` before moving it into place; a
mismatch deletes the file and fails the run — never a silent fallback to an
upstream host. Outside the manifest, two downloads are pinned in the script
itself and checked the same way: Microsoft's ONNX Runtime archive (below)
and the two font archives of `--with-fonts` (the Debian `fonts-liberation`
package, by the digest in Debian's own index, and the DejaVu release
tarball). What is left — the upstream hosts a downloader falls back to when
the release lacks an asset (Hugging Face, RapidOCR's hub, PaddleOCR on
GitHub), and the models that live only there (the ASR presets, `--embed`,
`--with-ner` until the release hosts a copy) — has nothing to be checked
against, and under the default `auto` is accepted as it comes (`auto` also
only warns about a release or an asset without a digest).
`DOCLING_RS_MODELS_VERIFY=require` is the mode for a build that must fetch
nothing unverified: a missing manifest or an unlisted release asset is
fatal, and a URL outside the release is **not requested at all** — a
fallback is passed over (a model the release lacks is then an error, not a
quiet switch of host), an optional file is skipped with a note, and an
upstream-only model fails naming itself; host it in a release of your own
(`DOCLING_RS_MODELS_URL`, with its `SHA256SUMS`) to have it under
`require`. A file already on disk is not hashed again (`--force` re-fetches
and checks), and `DOCLING_RS_MODELS_SUMS` pins the manifest itself — a
saved `SHA256SUMS`, with a snapshot release behind `DOCLING_RS_MODELS_URL` —
so an asset the rolling release replaced since fails too. The
manifest travels over the same TLS connection as the assets: it catches a
corrupted or truncated transfer, a tampered mirror behind
`DOCLING_RS_MODELS_URL` and a swapped release asset, not a peer able to
forge the certificate of both (that is the TLS stack's job: the bundled
Mozilla roots in `webpki-roots`, the distrusted-key list in `rustls-webpki`,
both pinned in `Cargo.lock` and bumped on a root-program incident). The `docling.rs-cuda` npm package
verifies its binaries the same way (`manifest.json` of its release).

The one native dependency that is *not* a release asset of this repository
on most platforms is the ONNX Runtime an `ort-load-dynamic` build `dlopen`s
(#504): for that build the supported runtime is Microsoft's own release
archive of the version the linked builds carry, pinned by archive digest,
library digest and upstream commit in `download_dependencies.sh`
(`--with-onnxruntime` fetches, checks and installs it), and the s390x build
of this repository carries its own `GIT_COMMIT_ID` / `BUILD_INFO` record.
Which bytes are supported, how to verify an install, and where its
advisories live (Microsoft's, outside `cargo audit`'s reach):
[`IBMZ.md` → Runtime provenance & advisories](IBMZ.md#runtime-provenance--advisories)
(#954).

### External programs

Some inputs and options run a program the converter does not ship, on
content derived from the untrusted document:

- **`ffmpeg`** — audio and video inputs. Audio decodes in-process
  (symphonia) first; what symphonia cannot read (Ogg Opus, AVI, …) is piped
  through `ffmpeg` (input on stdin, PCM on stdout). Video frames are always
  extracted by `ffmpeg`, from a temporary copy of the file.
  `DOCLING_FFMPEG` names the binary, else `ffmpeg` on `PATH`; without it
  those audio files fail and video converts as a transcript only.
- **`tesseract`** — only with `--ocr-engine tesseract` (`DOCLING_RS_OCR_ENGINE`):
  one process per page crop. `DOCLING_TESSERACT` names the binary,
  `DOCLING_RS_TESSDATA_DIR` its language data.
- **Chromium** — only with the `web-browser` Cargo feature and
  `--use-web-browser`, **unsandboxed** (see the threat model).
  `DOCLING_RS_CHROME` names the binary.

These calls carry **no timeout**: a decoder that hangs on a crafted file
blocks that conversion (and, in `docling-serve`, holds one of its
`--concurrency` slots) until the process is killed, and the PCM `ffmpeg`
writes for a long audio track is buffered in memory without a cap. The trust
assumption is the same as for Chromium: they run with the converter's
privileges, on input you accepted. Pin the binary paths to a directory the
service user cannot write, and when converting untrusted media at scale run
the converter (or the whole server) under an external CPU-time / memory
limit — a container cgroup or `systemd` `RuntimeMaxSec` / `MemoryMax`.

### Secrets

- `DOCLING_RS_VLM_API_KEY` is sent as a bearer token to the VLM endpoint —
  the operator's `DOCLING_RS_VLM_ENDPOINT`, or a request-supplied
  `vlm_endpoint` / `picture_description_endpoint` (behind `--allow-url-fetch`). A caller who may choose the
  endpoint therefore receives the server's key: pin the endpoint
  server-side when a key is set.
- `DOCLING_SERVE_API_KEY` (or `--api-key`) is docling-serve's own access key
  (below). Prefer the variable: a command-line flag shows up in the process
  list.
- `DOCLING_RS_MCP_TOKEN` (or `--bearer-token`) is the bearer token
  `docling-rs mcp --http` requires (below) — the variable for the same
  reason.
- A document password (`password`; CLI `--password`) is only handed to
  the decryption — never logged or echoed in an error. On a shared machine
  give the CLI `--password-file PATH` instead: `--password` shows up in the
  process list. Office documents also get their format's **published
  default password** tried after the given one (#625): PowerPoint's
  `/01Hannes Ruescher/01` and Excel's `VelvetSweatshop` — the passwords
  Office itself uses for files protected only against editing, which it
  opens without prompting. A file "protected" that way is therefore
  converted without a password, exactly as Office would show it; this
  includes such files sent as attachments.

XML safety (verified, no change needed): the DOM parser (`roxmltree`) never
resolves external entities (no XXE) and caps entity-reference depth/count (no
"billion laughs"); OOXML parts are read **into memory by name**, never
extracted to disk, so there is no zip-slip path.

### `docling-serve` (HTTP conversion API)

- **URL fetch is off by default** (`--allow-url-fetch` to enable). When
  enabled, the target host is resolved and refused if any address it maps to
  is not globally routable — loopback, private, link-local, unique-local,
  CGNAT, multicast, reserved, `0.0.0.0/8`, benchmarking `198.18/15`, the
  documentation and IETF ranges, NAT64 `64:ff9b::/96` and 6to4 (docling-core's
  `is_global` rule; blocks `169.254.169.254` cloud metadata and internal
  services). The check is enforced **at connect time** (#752): the connection
  goes only to the addresses validated in the same resolution, so a
  DNS-rebinding server cannot pass the check with a public answer and then
  point the connect at `127.0.0.1`. Behind an HTTP proxy (`HTTPS_PROXY`…) the
  proxy resolves the target, so a proxied request relies on the pre-flight
  check alone, as docling's does. HTTP redirects
  are disabled (no public→internal bounce); and the fetched response is size-
  capped (256 MiB, `DOCLING_RS_MAX_FETCH_BYTES`). For local development,
  `DOCLING_RS_ALLOW_PRIVATE_IP_FETCH=1` disables the IP block-list so a
  `localhost` target can be fetched — leave it unset in production.
- A crafted PDF/image that panics inside the pipeline no longer **poisons**
  the shared mutex — the lock recovers, so one bad document can't turn into a
  permanent outage of the endpoint. The panic itself is that request's
  failure on every route: a `500` naming it for a single document, the
  item's failure in a batch or an async job (the other documents still
  convert), and counted as a failed conversion. (The streamed Markdown
  route — `to=md`, the default — used to answer a panicked PDF or image with
  `200` and an empty body, which a client cannot tell from an empty
  document.)
- **Image sources (`image_sources`, #646; `fetch_images` is its `remote`
  alias)** — which `<img src>` / `![…](…)` / `cid:` references the
  declarative backends resolve. `embedded` (`data:` URIs and parts of the
  same container — EPUB/MHTML entries, email `cid:` attachments) touches
  neither the filesystem nor the network and is the tier to run on untrusted
  input. `local` reads files only **under the source file's directory**: a
  relative path is canonicalized (so `..` and symlinks resolve) and must
  still be inside; absolute paths and `file://` are never read (a document
  naming `/etc/hosts` gets a placeholder). `remote` is outbound fetch, so it
  lives behind the **same `--allow-url-fetch` gate** as URL inputs: with the
  flag off (the default) the request is held to `embedded` (pictures that
  need the network stay placeholders) and the web UI greys the checkbox; and
  `local` is refused (400) unless the operator started the server with
  `--allow-local-images`. A remote fetch carries the same SSRF guard,
  enforced at connect time — a host resolving to any non-global address is
  skipped — plus an
  optional **host allow-list** (`image_hosts`: exact names or `*.suffix`)
  that every redirect hop is held to, a connect/overall timeout (5 s / 20 s)
  and a redirect cap, so one slow or hostile image can't hang the conversion
  (and thus the server). `DOCLING_RS_ALLOW_PRIVATE_IP_FETCH=1` opts out of the
  IP block-list for local/intranet image servers, same as the URL fetch above;
  a host on the allow-list does **not** lift it.
- **`pipeline=vlm` with a request-supplied `vlm_endpoint`** (#304) — and
  `do_picture_description` with a request-supplied
  `picture_description_endpoint` (#670), which sends every picture of the
  document the same way — points the server's outbound traffic (page images
  included) wherever the caller says, so it sits behind the **same
  `--allow-url-fetch` gate** and the same resolve-and-refuse
  private-address check as URL inputs — as a pre-flight check only: the VLM
  client does not pin the connection to the validated addresses, so a
  rebinding DNS answer for a caller-supplied endpoint is not caught at
  connect time. The safer
  deployment is the operator-pinned mode: set `DOCLING_RS_VLM_ENDPOINT` /
  `DOCLING_RS_VLM_MODEL` on the server and let requests send only
  `pipeline=vlm` — the pinned endpoint is the operator's own choice, so it
  may be local (e.g. an Ollama on loopback) and needs no gate.
  A deployment that wants no VLM traffic at all refuses the pipeline
  outright: `--allowed-pipelines standard` /
  `DOCLING_SERVE_ALLOWED_PIPELINES=standard` (#1304, docling-serve#715)
  answers `pipeline=vlm` with a 422 before anything converts.
- **Authentication is optional and off by default.** With
  `DOCLING_SERVE_API_KEY` / `--api-key` set (#615, docling-serve's own
  scheme), every `/v1` and `/v1alpha` route requires a matching `X-Api-Key`
  header (401 otherwise); `/health`, `/ready`, `/metrics` and the docs page
  stay open. Without a key, bind to loopback (the default) or place an
  authenticating/policy proxy in front before exposing it.
- **The web UI can be left out.** `--no-ui` / `DOCLING_RS_ENABLE_UI=0`
  (#892; upstream's `DOCLING_SERVE_ENABLE_UI=0` too) serves no page at `/`
  — a server only machines call then shows a browser nothing but a 404
  naming the API. It removes no API surface: the page only calls `/v1`.

### `docling-rs mcp` (Model Context Protocol server, #669)

The MCP server converts documents **on behalf of a model**, whose tool calls
may be steered by the documents it reads (prompt injection) — so what a call
can reach is fixed by the operator's flags, not by the call. The same rules
hold however it is started: `docling-rs mcp`, the PyPI launcher
`uvx docling-rs-mcp` (the same Rust server, in the `docling-rs` wheel) or
the container image.

- **Local reads are confined to `--root DIR`** (repeatable; the working
  directory by default). A defaulted root that is the file-system root —
  where desktop clients often start servers — is refused: the server would
  otherwise read everything, so `/` takes an explicit `--root /`. A path
  is resolved against the first root, folded lexically (`..`) and refused if it leaves every root — before the file
  system is asked, so a probe learns nothing about what exists outside — and
  checked again after `canonicalize`, so a symlink inside a root cannot lead
  out. Options that name files (`xbrl_taxonomy`, a copybook path in
  `ebcdic_layout`) are held to the same roots; `asr_model` must be a preset
  name.
- **Writing is off by default** (#1694). Only `--allow-write DIR` offers
  `convert_batch` — without it the tool is not listed and a call is
  refused. Its `output_dir` is folded lexically and refused when it leaves
  `DIR` before anything is created; each missing directory is then created
  one level at a time inside the canonical parent, and an existing one that
  is a symlink is followed only when its target stays under `DIR`. A file
  is created with `O_EXCL` (an existing file or a dangling symlink is an
  error of its own); `overwrite: true` replaces a regular file, never a
  symlink or an input of the same batch. The batch reads local files only
  (no URLs, no `data:`), held to `--root` like the other tools, and at most
  1000 files a call.
- **URLs are off by default** (`--allow-url-fetch`). Enabled, a fetch goes
  through `docling::fetch`: the docling-serve block-list (every non-global
  address, enforced at connect time) applied to **every redirect hop**, which
  are followed by hand (at most 5), the 256 MiB `DOCLING_RS_MAX_FETCH_BYTES`
  cap, and 10 s connect / 300 s overall timeouts.
  `DOCLING_RS_ALLOW_PRIVATE_IP_FETCH=1` lifts the block-list, as above.
  Remote images (`image_sources=remote` / `fetch_images`), a request-supplied
  `vlm_endpoint` and the headless browser are behind the same flag, with
  docling-serve's rules (remote images fall back to `embedded`).
- **`--http` binds loopback** (127.0.0.1:3001) and refuses any other
  address without `--allow-remote`. On loopback, rmcp's `Host` check stops
  DNS rebinding and an `Origin` allow-list (localhost only; requests
  without an `Origin` — every non-browser client — pass) stops a web page in
  the user's browser from driving the server. A bearer token
  (`--bearer-token` / `DOCLING_RS_MCP_TOKEN`) is compared in constant time;
  without one, a remote bind is refused — whoever reaches the port can read
  the files under the root — unless `--no-auth` says something in front of
  the server authenticates (it then starts with a warning).
- stdio is the JSON-RPC wire: nothing in the conversion path writes to
  stdout (diagnostics go to stderr), and child processes (ffmpeg, Tesseract)
  run with captured output.

### `docling-rag` (retrieval API)

Fail-closed API-key auth (`X-Api-Key` / `Bearer` / `?api_key=` for browser
links); all vector-store SQL is parameterized (no injection); uploaded
filenames are reduced to a single path segment and the markdown-dump path
keeps only `Normal` components (no traversal); served markdown is
`text/markdown` (not rendered HTML) and the UI escapes all interpolated
fields.

The server's own state (#1359) — settings changed at run time, watched
collections, webhooks — lives in the same database (`rag_meta`):

- **Secrets at rest.** Stored API keys (`llm.api_key`, `embed.api_key`,
  `store.pinecone_api_key`), the document store's URL (`store.database_url`,
  for its password), the Google client secret, connection credentials and
  webhook signing secrets are sealed with AES-256-GCM under a key derived
  from `RAG_MASTER_KEY` (at least 16 characters; give it a random value,
  `openssl rand -base64 32` — the derivation is no password hash). The key
  comes from the environment only, never from the database; without it the
  server refuses to store a secret, and a sealed value tampered with or
  sealed under another key fails to open (it is skipped with a warning).
  The API never returns a secret: settings report `set: true`, a webhook's
  secret is shown once, at creation. Nor does it send one somewhere new: a
  change of `llm.base_url`, `embed.base_url` or `store.pinecone_host` —
  stored with `PUT /api/settings` or only tried with
  `POST /api/settings/test` — is refused unless it gives that provider's
  key in the same request, so the key in force (stored, or from the
  environment) cannot be collected by pointing its provider at another
  server. Rotating `RAG_MASTER_KEY` means setting the stored secrets again.
- **Engine-only settings.** The server's own database (`RAG_DB_BACKEND` /
  `RAG_DATABASE_URL`), the embedding dimension, the HTTP address, the API
  keys and the master key cannot be changed through the API; the settings
  view shows database URLs with their password redacted. The index can move
  (`store.*`, #1362): an API-key holder can point it at any database the
  server can reach — the key is an admin key.
- **The web app** (#1362) is one page served at `/` with a
  Content-Security-Policy: its own inline code only, `connect-src` the same
  origin, `img-src 'self' data:` (a converted document's Markdown — rendered
  with marked and sanitized with DOMPurify — cannot make the browser load a
  remote image or script), `font-src 'self' data:` (the page's own typeface,
  inlined into it), `frame-ancestors 'none'`, no referrer. The sanitizer also
  drops forms, form controls, style sheets and `style` attributes from a
  document: a form could send the reader to another site at a click, which
  the policy does not govern, and styling could dress the app up as something
  else. The browser demo's Markdown preview (`crates/docling-wasm/www/preview.js`)
  renders with the same two libraries under the same rule. It stores
  the API key and UI preferences in the browser's `localStorage` — anyone
  with access to that browser profile has the key; use a dedicated key per
  person and remove it from `RAG_API_KEYS` to revoke. The page keeps no
  conversation server-side; chat history lives in the tab.
- **Containers** (#1363): the `docling-rs-rag` image binds 0.0.0.0:8080
  inside the container — the compose examples publish it on 127.0.0.1 only;
  put TLS in front before exposing it. `RAG_API_KEYS` and `RAG_MASTER_KEY`
  are required at run time and belong in an env file or a secret store, not
  in the compose file; back the master key up with the data — without it
  the stored secrets cannot be opened. The local compose example sends
  nothing off the host by configuration (Postgres and Ollama only, no remote
  images, no Drive until connected); a firewall egress rule enforces it.
- **Watched folders.** A `folder` collection reads any directory the
  service account can read; set `RAG_FOLDER_ROOTS` (comma-separated) to
  confine collections to those trees. The walk follows no symlink, and a
  file is read only after its canonical path is checked against the root.
  A collection's root and the folder picker's `path` are resolved (`..`
  and symbolic links) and checked against the roots before anything about
  them is answered, and every refusal is the same `400` — a missing path,
  a file and a directory outside the roots read alike, so the API reveals
  nothing about what exists outside `RAG_FOLDER_ROOTS`. Unset, an API-key
  holder can index (and read back) any directory the service can read:
  set it on any server others can reach.
- **Google Drive connections** (#1361). The OAuth flow asks for
  `drive.readonly` only — the server can read what the account can see and
  change nothing in Drive. It runs the authorization-code flow with PKCE
  (S256) and a one-time `state` that expires after 15 minutes;
  `/oauth/callback` is the one unauthenticated endpoint that acts, and only
  for a `state` an API-key holder started. The refresh token, or a service
  account's private key, is sealed under `RAG_MASTER_KEY` (connecting is
  refused without it), never returned by the API and never logged; access
  tokens live in memory for their hour. Everything a connection's account
  can read, an API-key holder can index and search — connect an account (or
  share folders with a service account) scoped to what the RAG should see.
  A refused grant marks the connection `error` and stops its collections'
  syncs; revoke access from the Google account
  (myaccount.google.com/permissions) to cut it off.
- **Webhooks.** Each delivery is signed — `X-Docling-Signature: sha256=` +
  HMAC-SHA256 over `"{X-Docling-Timestamp}.{body}"` — so a receiver can
  reject forged and (by the timestamp) replayed calls. Webhook URLs are
  whatever an API-key holder registers: the server will POST event JSON
  (paths, document ids, errors) to them, from inside your network — to that
  address only: a redirect is not followed and counts as a failed delivery.
- **The event stream** (`GET /api/events`, a WebSocket) takes the same API
  key, as a header or `?api_key=` (browsers cannot set WebSocket headers).
- **Storage credentials** (#1360) — `RAG_DATABASE_URL` (Postgres, MongoDB:
  shown with its password redacted), `PINECONE_API_KEY`, `RAG_EMBED_API_KEY`
  — come from the environment, or from the settings API that overrides it
  (`store.database_url`, `store.pinecone_api_key`, `embed.api_key`): set
  there they are stored sealed and never returned, as *Secrets at rest*
  above says. Pinecone is reached over HTTPS with the
  key as `Api-Key`; vectors carry only the document and collection ids as
  metadata, never chunk text. Keyword queries reach SQLite FTS5 and
  Postgres `to_tsquery` as bound parameters of quoted, alphanumeric terms
  (operators in a query are only words), and MongoDB `$text` as a value.

## Known residual

One vulnerability advisory is open in the root lockfile and accepted until
its fix can be taken; the bindings' lockfile (`crates/docling-py`) has none.

- **`libsqlite3-sys` 0.30.1 (RUSTSEC-2026-0459, CVE-2026-119375, medium).**
  The crate bundles SQLite 3.46.0. SQLite before 3.54.0 can return
  uninitialized page-cache memory when it opens a database together with a
  `-wal` file whose page size differs from the database's: a crafted pair of
  files makes ordinary queries return stale bytes of the process's memory.
  The vector is local — the process has to open files someone else wrote.
  - *Where it is linked:* only `docling-rag`'s SQLite store (its `sqlite`
    feature, through `sqlx`). The converter, the CLI, `docling-serve` and the
    Python / Node / wasm / C bindings do not link SQLite at all.
  - *Exposure:* the store opens one file, the operator's `RAG_DATABASE_URL`
    (`sqlite://data/rag.db` by default), which the process creates itself; no
    request, upload or ingested document names a database. It takes write
    access to that directory to plant a crafted pair — keep the store's
    directory writable by the service account only, or use the Postgres
    store (a build with the `postgres` feature and
    `RAG_DATABASE_URL=postgres://…`), which opens no SQLite file.
  - *Why it is not bumped:* cargo links one `libsqlite3-sys` per build and
    `sqlx` owns the range — 0.8.6 pins `^0.30.1`, and 0.9.0 (which also needs
    Rust 1.94, above this workspace's 1.92) stops at `< 0.38.0`. The patched
    releases are `>= 0.39.0`. The bump follows the first `sqlx` release that
    admits them; the ignore in `deps-update.yml` is dropped with it.

The `quick-xml` (RUSTSEC-2026-0194 / -0195) and `zip` 8.x
(RUSTSEC-2026-0367 / -0368 / -0369) residuals of earlier releases are gone —
`calamine` 0.37 moved to `quick-xml` 0.41 and `zip` 9, and the last
`quick-xml` 0.38 came through `object_store` 0.12, bumped to 0.14 (#952).
`calamine` 0.38 (RUSTSEC-2026-0628: crafted `.xls` / `.xlsb` / `.ods` record
offsets, lengths and indices panicked or drove unbounded allocations) is
bumped to 0.39 (#1271), which bounds them and reads the OLE2 container
through the maintained `cfb` crate.

One *maintenance* warning (`INFO unmaintained`, not a vulnerability) remains
and is tracked, not suppressed (#952):

- **`paste` 1.0.15 (RUSTSEC-2024-0436).** A build-time proc-macro, reached
  only through `tokenizers` 0.20 (the `chunking` feature's token counter) —
  the OpenEXR / AVIF codecs that also pulled it in through `image`'s default
  features were dropped (#952; nothing here decodes either). It runs at
  compile time only and never sees input; `tokenizers` 1.0 (release
  candidates at this writing) drops it, and the bump follows its stable
  release.

`ttf-parser` (RUSTSEC-2026-0192, unmaintained since June 2026) left the tree
with #952 too: the page renderer's font programs — embedded TrueType /
OpenType and bare CFF (Type1C) — are read by `skrifa` / `read-fonts`
(Google Fonts' `fontations`, the advisory's recommendation), which is
maintained and fuzzed; it is reachable from a crafted PDF, like every parser
here, and bounded the same way (`DOCLING_RS_MAX_RENDER_PIXELS`, the
per-document timeouts).

`instant` and `rustls-pemfile` (unmaintained) left the tree with
`lapin` 2 → 4 (#952), whose rustls is pinned to `ring` so no `aws-lc-sys`
C build enters it.

## Running the audit

```sh
cargo audit         # known-CVE scan of the dependency tree
```

CI runs the same scan weekly over both committed lockfiles (the `audit` job in
`.github/workflows/deps-update.yml`; an accepted residual advisory goes into
its `AUDIT_IGNORES` *and* the "Known residual" section above — keep the two
in sync; RUSTSEC-2026-0459 is the one entry at this writing). A new finding fails
that job — the red run is the alarm — and triggers `audit-fix`, which runs
`cargo audit fix` on both lockfiles and opens a `fix(deps):` PR with the
semver-compatible bump when one exists; an advisory that needs a new major
version is reported in the job log and stays a manual change.
