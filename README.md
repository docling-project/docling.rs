# docling.rs

<p align="center">
  <img src="https://raw.githubusercontent.com/docling-project/docling.rs/refs/heads/master/docs/assets/logo.svg" alt="docling.rs — a duck feeding a document into a meat grinder" width="240">
</p>

<p align="center">
  <a href="https://github.com/docling-project/docling.rs/actions/workflows/ci.yml"><img src="https://github.com/docling-project/docling.rs/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://docling-project.github.io/docling.rs/"><img src="https://img.shields.io/badge/demo-live-brightgreen" alt="Live browser demo"></a>
  <a href="https://opensource.org/licenses/MIT"><img src="https://img.shields.io/github/license/docling-project/docling.rs" alt="License MIT"></a>
  <a href="https://crates.io/crates/docling"><img src="https://img.shields.io/crates/v/docling?logo=rust" alt="crates.io version"></a>
  <a href="https://pypi.org/project/docling-rs/"><img src="https://img.shields.io/pypi/v/docling-rs?logo=pypi&logoColor=fff" alt="PyPI version"></a>
  <a href="https://www.npmjs.com/package/docling.rs"><img src="https://img.shields.io/npm/v/docling.rs?logo=npm&logoColor=fff" alt="npm version"></a>
  <a href="https://github.com/docling-project/docling.rs/releases"><img src="https://img.shields.io/github/v/release/docling-project/docling.rs?label=release&logo=github" alt="GitHub release"></a>
  <a href="https://crates.io/crates/docling"><img src="https://img.shields.io/crates/d/docling?label=crates.io%20downloads" alt="crates.io downloads"></a>
  <a href="https://pepy.tech/projects/docling-rs"><img src="https://static.pepy.tech/badge/docling-rs/month" alt="PyPI downloads/month"></a>
  <a href="https://www.npmjs.com/package/docling.rs"><img src="https://img.shields.io/npm/dm/docling.rs?label=npm%20downloads" alt="npm downloads/month"></a>
</p>

**docling.rs** converts documents — PDF, Office, HTML, scans, audio — into
Markdown, docling JSON and the other shapes an LLM or a RAG pipeline can
read. It is a Rust port of
[docling](https://github.com/docling-project/docling), started at IBM Research
and now an LF AI & Data project: the same output from one static binary — byte
for byte on most Office, HTML and other declarative files, scored against
docling's own groundtruth on PDF
([the numbers](#conformance-with-python-docling)). No Python, no PyTorch.

Pulling text out of a PDF is easy. Keeping its *structure* — headings in
order, tables as tables, scanned pages read — takes layout analysis, table
recognition and OCR. docling has the models for that, and a Python stack to
match. docling.rs runs the same models from a single binary: a PDF converts
14.5× faster than in a default docling install at an eighth of the memory
(4.6× against a CPU-only one), Office and HTML 6–30× faster
([measured](#performance)), and tables survive — cell recall 0.96 where
MarkItDown gets 0.28 ([measured](#conformance-with-microsoft-markitdown)).


**🌐 [Try it in your browser](https://docling-project.github.io/docling.rs/)**
first — the converter as wasm, OCR included; nothing leaves your device.


**Coming from [MarkItDown](https://github.com/microsoft/markitdown)?**
`pip install docling-rs`, swap one import —
`from docling_rs.markitdown import MarkItDown` — and keep its API, every
format it converts included, with real layout analysis, tables and OCR
behind it: [guide](./docs/MARKITDOWN.md),
[measured side by side](#conformance-with-microsoft-markitdown).

**Coming from [Marker](https://github.com/datalab-to/marker)?**
`pip install docling-rs`, swap the imports —
`from docling_rs.marker.converters.pdf import PdfConverter` — and keep its
API: `create_model_dict`, `text_from_rendered`, the JSON block tree, chunks,
`marker_single`'s CLI and output layout, with docling's layout analysis,
TableFormer and OCR behind it and no PyTorch or inference server:
[guide](./docs/MARKER.md), [measured side by side](#conformance-with-marker).

**Coming from [MinerU](https://github.com/opendatalab/MinerU)?**
`pip install docling-rs`, swap the imports —
`from docling_rs.mineru.parser import parse` — and keep MinerU 4's SDK:
`ParseResult`, `markdown()`, the Middle JSON, Content Lists and Structured
Content, `save()`'s layout and `mineru-kit parse`, with docling's layout
analysis, TableFormer and OCR behind it and no DocVortex or llama.cpp:
[guide](./docs/MINERU.md), [measured side by side](#conformance-with-mineru).

## Install

```bash
# CLI + models (Linux x64/arm64/s390x + macOS arm64 prebuilt; builds from source elsewhere)
curl -fsSL https://raw.githubusercontent.com/docling-project/docling.rs/master/scripts/install/install.sh | bash
docling-rs example.pdf          # Markdown on stdout

# or from crates.io; --cli puts the models where the installed binary looks
cargo install --locked docling-cli
curl -fsSL https://raw.githubusercontent.com/docling-project/docling.rs/master/scripts/install/download_dependencies.sh | sh -s -- --cli

pip install docling-rs          # Python — drop-in for docling's, MarkItDown's, Marker's and MinerU's APIs
npm install docling.rs          # Node.js / Bun
cargo add docling               # Rust library

# containers, models baked in (-cuda variants for NVIDIA)
docker run --rm -v "$PWD:/data" ghcr.io/docling-project/docling-rs paper.pdf
docker run -p 127.0.0.1:5001:5001 ghcr.io/docling-project/docling-rs-serve
```

Office, HTML, Markdown and e-mail need no models. PDF, images and audio need
the ONNX models (layout, OCR, TableFormer, Whisper; under 1 GB): `install.sh`,
`--cli` and the containers bring them along; with `pip`, run
`python -c "import docling_rs; docling_rs.download_models()"` once; with `npm`
or a checkout, run `download_dependencies.sh` where you convert
([details](#getting-the-ml-models)). Windows: [`docs/WINDOWS.md`](./docs/WINDOWS.md).

**Depending on several docling.rs crates.** The crates are released together,
and each one requires its siblings at the exact same version (`=X.Y.Z`). If
your `Cargo.toml` lists `docling` and `docling-core` (or `docling-pdf`,
`docling-asr`, `docling-onnx`), give them all the same version and upgrade them
together (`cargo update -p docling -p docling-core`): a newer `docling-core`
alone (`cargo update -p docling-core --precise …`, or a newer version in your
manifest) fails to resolve. Older releases required their siblings with a
caret, so an older `docling` can pick up a newer, incompatible `docling-core`
and stop compiling: install the binaries with `cargo install --locked`, and
pin `docling-core` to `docling`'s exact version in your own manifest.

## Use

```bash
docling-rs report.pdf > report.md               # Markdown (streamed page by page)
docling-rs report.pdf --to json                 # docling JSON; also html, text, latex, typst, pandoc, dclx, vtt, chunks, images
docling-rs --input ./docs --output ./out        # a directory tree; --jobs N in parallel
docling-rs https://example.com/paper.pdf        # URLs, data: URIs and stdin (`-`) too
docling-rs https://www.youtube.com/watch?v=ID   # a YouTube video: title, description, caption transcript (--to vtt keeps the timing)
docling-rs --help                               # every flag: OCR, page ranges, images, enrichment, redaction …
```

```python
from docling_rs import DocumentConverter       # was: from docling.document_converter import …
doc = DocumentConverter().convert("report.pdf").document
print(doc.export_to_markdown())
```

```js
import { convertFileAsync } from 'docling.rs'
const { content } = await convertFileAsync('report.pdf', { to: 'markdown' })
```

```rust
use docling::{DocumentConverter, SourceDocument};
let result = DocumentConverter::new().convert(SourceDocument::from_file("report.pdf")?)?;
println!("{}", result.document.export_to_markdown());
```

```bash
curl -F file=@report.pdf 'localhost:5001/v1/convert?to=md'   # the server; OpenAPI at /openapi.yaml
```

Same options, same outputs on every surface — every option in
[`docs/OPTIONS.md`](./docs/OPTIONS.md).

## Highlights

- **From Python docling:** `from docling_rs import DocumentConverter`;
  `result.document` is a genuine `DoclingDocument`
  ([migration notes](./crates/docling-py/README.md#migrating-from-python-docling)).
- **Every docling format, and a few it lacks** — the table under
  [Status](#status), docling's own formats validated against live docling
  ([Conformance](#conformance-with-python-docling)).
- **Every output docling has:** Markdown (docling's, or a stricter dialect),
  docling JSON, HTML, plain text, DocLang, LaTeX, WebVTT subtitles, RAG chunks
  and page images — plus Typst and the Pandoc AST (→ DOCX, EPUB, reST… through
  pandoc)
  ([output formats](./crates/docling/README.md#output-formats)).
- **From any language:** Rust, Python, Node.js / Bun, the browser (wasm,
  fully client-side), Kotlin, and C, C++, C#, Go, Java, Swift and Zig through
  one C header, any HTTP client, the shell
  ([Integration](#integration--using-doclingrs-from-your-language)).
- **A drop-in server for docling-serve:** it works as Open WebUI's Docling
  content-extraction engine — point *Docling Server URL* at
  `http://<host>:5001` — and n8n, Dify and LangChain clients work unchanged
  ([`docling-rs serve`](#http-conversion-api--docling-rs-serve),
  [Open WebUI setup](./crates/docling-serve/README.md#open-webui)).
- **AI agents (MCP):** `docling-rs mcp` gives Claude Desktop, Claude Code,
  Cursor or VS Code MarkItDown's `convert_to_markdown` tool, plus `convert`
  for JSON, chunks and the rest — `uvx docling-rs-mcp`, or
  `claude mcp add docling -- docling-rs mcp` ([MCP server](#mcp-server--docling-rs-mcp)).
- **LangChain and LlamaIndex:** `pip install langchain-docling-rs` —
  langchain-docling's `DoclingLoader` on the Rust engine, one import to swap
  ([details](./crates/docling-py/README.md#langchain));
  `pip install llama-index-readers-docling-rs` — the same for `DoclingReader`
  ([details](./crates/docling-py/README.md#llamaindex)).
- **AutoGen:** `pip install "docling-rs[autogen]"` — `DoclingIndexer` fills
  any AutoGen memory with chunks that carry their pages, `DoclingConvertTool`
  lets an agent read documents ([details](./crates/docling-py/README.md#autogen)).
- **Microsoft Agent Framework:** `pip install "docling-rs[agent-framework]"` —
  AutoGen's successor: `DoclingIndexer` fills any Agent Framework vector
  store, `DoclingContextProvider` puts the relevant chunks with their pages
  into each turn ([details](./crates/docling-py/README.md#microsoft-agent-framework)).
- **Your own formats:** register a backend for a format docling.rs does not
  read — or to read one of its formats your way — from Rust, Python
  (`@docling_rs.register_backend(extensions=["rtf2"])`, and MarkItDown's
  `register_converter` and plugins) or Node.js, ahead of the built-in formats
  ([pluggable backends](./crates/docling/README.md#pluggable-backends)).
- **RAG:** `docling-rag` — watched folders and Google Drive, indexed and
  searched, with a web app and cited chat ([RAG subsystem](#rag-subsystem)).
- **Runs where you are:** Linux x64 / arm64 / s390x, macOS (Apple Silicon) and
  Windows prebuilt (CLI, wheels, npm), Intel macs from source, containers for
  the three Linux targets; NVIDIA CUDA and TensorRT, DirectML (a prebuilt
  Windows CLI), CoreML, and WebGPU in the browser as opt-in accelerators
  ([GPU](./docs/MODELS.md#gpu-execution-providers-optional-off-by-default),
  [IBM Z](./docs/IBMZ.md)).

Developed with **Claude Code** and _[TENET](https://github.com/artiz/tenet/tree/master)_ (minimalistic AI-driven development framework).

## Status

Every format in docling's pipeline converts — plus a few docling lacks. A
file with no or an unknown extension, stdin, an upload or a `data:` URL is
typed by its content (`InputFormat::detect`, `docling_rs.detect_format`,
`detectFormat`: the packages, the OLE files, PDF, images, audio and video,
iWork, XML, JSON, notebooks, messages, …), and a file that fails under its
extension is checked by content and converted as what it really is, with a
warning.

| Category | Formats |
|---|---|
| Text & markup | Markdown, AsciiDoc, reStructuredText, Org, HTML, MHTML, LaTeX (multi-file arXiv projects, math, tables); plain text and source code (`.py`, `.yaml`, `.log`, … — any text file, as a code block or paragraphs), generic JSON / JSON Lines and XML (kept as code blocks); RSS / Atom / RDF feeds (`.rss`, `.atom`, `.rdf` or a bare `.xml`: the feed's title, each item's heading, date and body); Jupyter notebooks (`.ipynb`: markdown cells, code cells in the kernel's language, outputs on request) |
| Word processing | DOCX, Word 97–2004 `.doc` (and Word 6/95, 1.x/2.0), ODT, OpenOffice / StarWriter, AbiWord, WordPerfect, MS Works, Hancom HWP / HWPX, Lotus Word Pro, MacWrite / Word for Mac / ClarisWorks, T602, Palm e-texts, print files (`.prn`), EPUB, FictionBook (`.fb2`), RTF |
| Presentations | PPTX, PowerPoint 97–2003, ODP and OpenDocument drawings (`.odg`, read like slides), OpenOffice / StarImpress |
| Spreadsheets | XLSX, XLSB, Excel 97–2004, ODS, CSV / TSV, dBase, DIF, SYLK, Lotus 1-2-3, Quattro Pro, MS Works, Kingsoft `.et` |
| Diagrams · Apple iWork | Visio, SVG, CGM (its text) · Pages, Numbers, Keynote |
| PDF & images | PDF (layout, TableFormer, OCR), PNG, JPEG, TIFF, BMP, WebP, GIF, HEIC, METS/GBS scans, DjVu |
| XML · docling native | JATS, DocBook, USPTO, XBRL, RIS (Austrian legal XML), OPML outlines, DocLang, BibTeX (`.bib`), MediaWiki exports and wikitext (`.wiki`, gzip too) · docling JSON, DocTags, DCLX |
| Email · notes · calendars · subtitles · mainframe | `.eml`, Outlook `.msg` · Box Notes (`.boxnote`) · iCalendar `.ics` (events, tasks, journal entries, free/busy) · WebVTT · EBCDIC records through a COBOL copybook, AFP / MO:DCA print streams |
| Audio · video | WAV, MP3, M4A, AAC, OGG, FLAC; MP4, AVI, MOV, MKV, WebM, MPEG — local Whisper or Parakeet, plus scene frames from video; a YouTube watch URL — the video's title, description and caption transcript as timed items (`--asr-lang` picks the language) |

Every extension, with what each backend does:
[`docs/MIGRATION.md`](./docs/MIGRATION.md#every-extension-by-category).

<details>
<summary><b>Installing ffmpeg</b> (optional — only for video frame sampling)</summary>

Any ffmpeg ≥ 4.x on `PATH` works; docling.rs shells out to the binary and
parses its output, so no dev headers/libraries are needed.

- **Debian/Ubuntu**: `sudo apt-get install ffmpeg`
- **Fedora**: `sudo dnf install ffmpeg-free` (or `ffmpeg` from RPM Fusion)
- **Alpine**: `apk add ffmpeg`
- **macOS**: `brew install ffmpeg`
- **Windows**: `winget install ffmpeg` (or `choco install ffmpeg`, or
  `scoop install ffmpeg`). Installing from a downloaded zip
  ([gyan.dev](https://www.gyan.dev/ffmpeg/builds/) /
  [BtbN](https://github.com/BtbN/FFmpeg-Builds/releases)) also works — either
  add the extracted `bin\` folder to `PATH`, or skip `PATH` entirely and point
  `DOCLING_FFMPEG` at the exe:
  `set DOCLING_FFMPEG=C:\tools\ffmpeg\bin\ffmpeg.exe`

Check with `ffmpeg -version`. `DOCLING_FFMPEG` overrides the binary used on
any OS; the docling-rs-serve Docker image ships ffmpeg preinstalled.

A trimmed, decode-only build (`--disable-everything --enable-…`) works too
(#853); docling.rs needs only: the `file` protocol; the demuxers of your
containers (`mov` for mp4/mov/m4v, `matroska` for mkv/webm, `avi`, `mpeg`);
the video decoders of your tracks (`h264`, `hevc`, `vp8`, `vp9`, `av1`,
`mpeg4`, `mpeg2video`, …) with their parsers; the filters `select`,
`metadata`, `fps`, `scale`, `showinfo`; the encoders `png` and
`wrapped_avframe`; the muxers `image2` and `null`. No audio component is
used — the transcript is decoded in Rust — and the scene scan maps the
video stream alone. Missing a component, ffmpeg fails the scene scan
(`Encoder not found`, `Invalid argument`) and the video converts as
transcript only; `DOCLING_RS_DEBUG=1` shows the message.
</details>

## Conformance with Microsoft MarkItDown

[MarkItDown](https://github.com/microsoft/markitdown) converts the same kinds
of documents to Markdown for LLMs. Measured side by side — MarkItDown 0.1.10
(`markitdown[all]`) and docling.rs 2.100.1 (release build), 4 vCPU,
no GPU, 2026-12-06 — on this repository's test corpus and (the 2026-10-25
run, MarkItDown 0.1.9) on MarkItDown's own OCR test set
([`scripts/conformance/markitdown_compare.py`](./scripts/conformance/markitdown_compare.py)):

| Corpus (files) | MarkItDown, warm | docling.rs, warm | Cold CLI call, MarkItDown / docling.rs | Word F1 | Table-cell recall | Heading recall |
|---|---|---|---|---|---|---|
| DOCX (40) | 4.40 s (1 failed) | **0.42 s** | 691 / **20** ms | 0.93 / **1.00** | 0.82 / **1.00** | 0.79 / **1.00** |
| PPTX (8) | 0.12 s (1 failed) | **0.02 s** | 624 / **6** ms | 0.80 / **0.97** | 0.55 / **1.00** | 0.86 / **1.00** |
| XLSX (17) | 0.67 s | **0.15 s** | 660 / **7** ms | 0.61 / **0.94** | 0.75 / **1.00** | — ¹ |
| HTML (32) | 0.24 s | **0.05 s** | 617 / **7** ms | 0.98 / **1.00** | 0.89 / **1.00** | 0.96 / **1.00** |
| CSV (9) | 0.06 s | **0.01 s** | 568 / **4** ms | 1.00 / 1.00 | 0.78 / **1.00** | — |
| EPUB (1) | 0.03 s | **0.01 s** | 608 / **11** ms | 0.99 / **1.00** | — | 1.00 / 1.00 |
| PDF (21), full layout + tables + OCR | **11.2 s** | 39.7 s | **698** / 892 ms | 0.64 / **0.993** | 0.28 / **0.96** | 0.00 / **0.92** |
| PDF (21), text layer only (`--text-layer-only`) | 11.2 s | **0.7 s** | — | 0.64 / **0.97** | 0.28 / 0.00 | 0.00 / 0.00 |

A failed file scores 0. ¹ Not scored: the stored XLSX groundtruth still
carries the `## <sheet name>` headings of an older docling, which neither
docling today nor docling.rs writes.

Accuracy is scored against Python docling's groundtruth, which favours
docling.rs by construction; the timings do not depend on it. Text drawn into
images (MarkItDown's own OCR test set) reads at 1.00 with docling.rs' local
OCR, against 0.00–0.33 for MarkItDown without an LLM. Method, caveats and the full
OCR comparison: [`docs/MARKITDOWN.md`](./docs/MARKITDOWN.md#how-the-comparison-is-scored).

## Conformance with Marker

[Marker](https://github.com/datalab-to/marker) (datalab's `marker-pdf`)
converts PDFs and, through a PDF render, Office files to Markdown for LLMs
with a layout model and OCR. Measured side by side — Marker 2.0.0
(`marker-pdf[full]`, its CPU default `fast` mode, llama.cpp for its OCR) and
docling.rs master after 2.51.3 (release build), 4 vCPU, no GPU, 2026-10-25 ³ —
on this repository's test corpus
([`scripts/conformance/marker_compare.py`](./scripts/conformance/marker_compare.py)):

| Corpus (files) | Marker, warm | docling.rs, warm | Cold CLI call, Marker / docling.rs | Peak RSS, Marker (client + servers) / docling.rs | Word F1 | Table-cell recall | Heading recall |
|---|---|---|---|---|---|---|---|
| PDF (18), full layout + tables + OCR | 1356 s | **64 s** | 32.6 s / **1.5 s** | 10.3 GB / **2.8 GB** | 0.93 / **0.997** | 0.41 / **0.94** | 0.66 / **0.91** |
| PDF (18), text layer only (`--text-layer-only`) | 1356 s | **0.75 s** | — | — / 74 MB | 0.93 / **0.97** | 0.41 / 0.00 | 0.66 / 0.00 |
| DOCX (38) | 707 s (1 failed) | **0.54 s** | 36.3 s / **23 ms** | 7.7 GB / **41 MB** | 0.89 / **1.00** | 0.57 / **1.00** | 0.73 / **1.00** |
| PPTX (8) | 4.6 s (3 failed) | **0.03 s** | 33.7 s / **13 ms** | 2.7 GB / **20 MB** | 0.49 / **0.97** | 0.41 / **1.00** | 0.43 / **1.00** |
| XLSX (14) | 379 s (2 failed) | **0.33 s** | 34.4 s / **12 ms** | 17.2 GB / **53 MB** | 0.66 / **0.95** | 0.58 / **0.98** | — ¹ |
| HTML (32) ³ | 1514 s | **0.06 s** | 29 min ² / **8 ms** | 8.8 GB / **21 MB** | 0.94 / **1.00** | 0.50 / **1.00** | 0.84 / **1.00** |
| EPUB (1) | 13.5 s | **0.08 s** | 69.9 s / **21 ms** | 6.0 GB / **19 MB** | 0.98 / **1.00** | — | 1.00 / 1.00 |

A failed file scores 0. ¹ Only one XLSX groundtruth carries a heading.
² The median HTML file needs OCR in Marker: a cold call starts its llama.cpp
server and loads the 1.2 GB OCR model first.
³ The HTML row is the earlier run's (docling.rs 2.46.2, another host): its
re-run here was stopped after 3 h 45 min — its warm pass done, the first cold
`marker_single` call had spent 97 minutes on one 855-byte file, Marker's OCR model
looping on one render (5,000+ tokens for a single block).

Accuracy is scored against Python docling's groundtruth, which favours
docling.rs by construction; the timings and memory do not depend on it.
Marker reads Office files, HTML and EPUB by rendering them to PDF and
running its vision models on the render; on CPU every page its text check
flags goes through a 1.2 GB vision-language OCR model in a llama.cpp server
that `pip install marker-pdf` does not bring (without it 4 PDFs, 9 DOCX, 10
HTML and the EPUB fail outright). Peak RSS counts Marker's client and its
inference servers. Marker's `balanced` mode (its published benchmarks) needs
a GPU. Method, caveats and the API map:
[`docs/MARKER.md`](./docs/MARKER.md#how-the-comparison-is-scored).

## Conformance with MinerU

[MinerU](https://github.com/opendatalab/MinerU) (OpenDataLab) converts PDFs,
images and Office files to Markdown and JSON for LLMs in four tiers — `flash`
(text layer, no models), `basic` (ONNX layout / table / OCR models),
`standard` and `advanced` (a vision-language model through llama.cpp).
Measured side by side — MinerU 4.3.0 and docling.rs 2.100.1
(release build), 4 vCPU, no GPU, 2026-12-06 — on this repository's test corpus
([`scripts/conformance/mineru_compare.py`](./scripts/conformance/mineru_compare.py)):

| Corpus (files) | MinerU `flash`, warm | MinerU `basic`, warm | docling.rs, warm | Cold CLI call, MinerU `flash` / `basic` / docling.rs | Peak RSS, MinerU `flash` / `basic` / docling.rs | Word F1 (`flash` / `basic` / docling.rs) | Table-cell recall | Heading recall |
|---|---|---|---|---|---|---|---|---|
| PDF (21), full layout + tables + OCR | 56.2 s | 142 s (+ 41 s model load) | **43.7 s** | 2.3 s / 4.6 s / **0.7 s** | 1.9 GB / 4.8 GB / 2.7 GB | 0.89 / 0.77 / **0.993** | 0.27 / 0.48 / **0.96** | 0.51 / 0.58 / **0.92** |
| PDF (21), text layer only (`--text-layer-only`) | 56.2 s | — | **0.66 s** | — / — / — | — / — / 114 MB | 0.89 / — / **0.97** | 0.27 / — / 0.00 | 0.51 / — / 0.00 |
| DOCX (40) | 2.21 s | flash only | **0.37 s** | 1389 ms / — / **24 ms** | 183 MB / — / **44 MB** | 0.96 / — / **1.00** | 0.83 / — / **1.00** | 0.97 / — / **1.00** |
| PPTX (8) | 0.14 s (1 failed) | flash only | **0.02 s** | 1376 ms / — / **7 ms** | 113 MB / — / **21 MB** | 0.81 / — / **0.97** | 0.91 / — / **1.00** | 1.00 / — / 1.00 |
| XLSX (17) | 0.66 s | flash only | **0.14 s** | 1217 ms / — / **9 ms** | 133 MB / — / **57 MB** | 0.78 / — / **0.94** | 0.75 / — / **1.00** | — ¹ |
| HTML (32) | 0.58 s | flash only | **0.07 s** | 1311 ms / — / **9 ms** | 143 MB / — / **27 MB** | 0.94 / — / **1.00** | 0.81 / — / **1.00** | 0.96 / — / **1.00** |
| EPUB (1) | 0.05 s | flash only | **0.01 s** | 1089 ms / — / **11 ms** | 92 MB / — / **21 MB** | 1.00 / 1.00 | — | 1.00 / 1.00 |

A failed file scores 0. ¹ Not scored: the stored XLSX groundtruth still
carries the `## <sheet name>` headings of an older docling.

Accuracy is scored against Python docling's groundtruth, which favours
docling.rs by construction; the timings and memory do not depend on it.
MinerU parses Office files, HTML and EPUB at `flash` only; `basic` is its
model tier on CPU; its `standard` tier (a 1.2 B vision-language model through
llama.cpp) took 138 s for one page on 4 vCPU in the earlier run and is not in
the table. Method, caveats and the API map:
[`docs/MINERU.md`](./docs/MINERU.md#how-the-comparison-is-scored).

## Conformance with Python docling

Every declarative format is compared against the live library — Markdown
byte for byte, JSON structurally (every key and value but `origin`/`version`
and re-encoded image bytes). Latest sweep, docling **2.159.2** with
docling-core 2.110.0 (2026-12-26), over the test corpus mirrored from 2.156
(`scripts/conformance/full_conformance.py`; ✅ all = every file matches):

| Format | Files | Markdown | JSON | Format | Files | Markdown | JSON |
|---|---|---|---|---|---|---|---|
| DOCX | 40 | 36 ² | 37 ² | iWork Pages | 3 | ✅ all | ✅ all |
| HTML | 32 | 31 ³ | ✅ all | iWork Keynote | 5 | ✅ all | ✅ all ⁷ |
| PPTX | 8 | 6 ⁹ | 2 ⁹ | EBCDIC | 3 | ✅ all | ✅ all |
| XLSX | 17 | 16 ² | 16 ² | JATS | 7 | 5 ⁴ | 6 ⁹ |
| ODF | 7 | ✅ all | ✅ all | DocLang | 15 | ✅ all | ✅ all |
| CSV | 9 | ✅ all | ✅ all | AsciiDoc | 5 | ✅ all | ✅ all |
| Markdown | 11 | 10 ¹⁰ | 7 ¹⁰ | USPTO | 9 | ✅ all | ✅ all |
| DeepSeek-OCR Markdown | 3 | ✅ all | n/a | EPUB | 1 | 0 ¹¹ | 0 ¹¹ |
| WebVTT | 4 | ✅ all | ✅ all | LaTeX | 8 | 2 ⁹ | 2 ⁹ |
| Email (`.eml`) | 2 | ✅ all | ✅ all | XBRL | 3 | 2 ⁸ | 0 ⁸ |

² Deliberate: `equations.docx` leaves out Word's hidden n-ary limits and writes `m:nor` runs as `\text{…}`; `docx_symbol_font_glyphs` maps five Wingdings lines to their Unicode glyphs. The rest (`drawingml`, `textbox`, `xlsx_emf`): in this run the live library returned no picture for DrawingML / EMF drawings, which are drawn here; against 2.156, where it drew them, DOCX was 38 / 38 and XLSX all.

³ Deliberate, whitespace only: a table inside a list item stays a table after the item, not at the item's content column.

⁴ Whitespace only: the blank lines upstream prints for a table's empty note items.

⁷ Against upstream's committed groundtruth; the live library writes the float32 boxes widened (`708.9999694824219` for `709.0`) in four of the five.

⁸ Both instances are Markdown exact and their JSON is identical to upstream's committed groundtruth; the live library's fact graph has since gained `dimension` cells (not ported), and the inline report differs in 4 Markdown lines.

⁹ Upstream moved in 2.157 – 2.159 and the port has not followed yet: PPTX body text is labelled `text` with an explicit `formatting`, and a linked or bold run is an inline group; the six LaTeX arXiv projects read differently (footnotes, `~`, floats); one JATS file's group parents. Against 2.156 these were PPTX all, LaTeX all / 7, JATS JSON all.

¹⁰ Deliberate (#1495, #1501): a code span alone in its paragraph stays inline code (`escaped_characters`), and a raw HTML block no longer nests the Markdown after it under its headings (three JSONs). Both columns matched before.

¹¹ Deliberate (#1629): one link — to another file of the book, `uncopyright.xhtml`, which the output does not have — leads to where that file starts, `#uncopyright.xhtml`. Exact but for it.

The residuals, with the exact files: [`docs/MIGRATION.md`](./docs/MIGRATION.md).
The PDF/image pipeline is pinned by a deterministic snapshot baseline and
scored against docling's groundtruth in
[`docs/PDF_CONFORMANCE.md`](./docs/PDF_CONFORMANCE.md).

## Performance

One fixture per format through published Python docling and the Rust release
binary (`scripts/test/performance.sh`); docling ÷ docling.rs, so bigger means
Rust wins by more. Measured 2026-12-26: docling 2.159.2 (the default PyPI
install, `docling[easyocr]`, torch 2.16 included) against docling.rs master
after 2.124.1, 4 vCPU, no GPU.

| File | Size | Peak-memory ratio | CPU ratio | Conversion speedup, docling warm ÷ docling.rs ‡ |
|---|---:|---:|---:|---:|
| `picture_classification.pdf` (PDF) | 208 KB | **8.1× less** | 0.7× | 14.5× |
| `docx_rich_tables_01.docx` (DOCX) | 3.1 MB | **31× less** | 1.3× | 9.4× |
| `wiki_duck.html` (HTML) | 240 KB | **34× less** | 1.3× | 30× |
| `elife-56337.nxml` (JATS XML) | 180 KB | **43× less** | 1.4× | 15× |
| `xlsx_04_inflated.xlsx` (XLSX) | 168 KB | **38× less** | 1.0× | 7.9× |
| `powerpoint_with_image.pptx` (PPTX) | 80 KB | **42× less** | 1.1× | 6.0× |
| `wiki.md` (Markdown) | 8 KB | **48× less** | 2.0× | 1.1× |
| `csv-comma.csv` (CSV) | 4 KB | **51× less** | 1.3× | 0.4× † |

† A 4 KB CSV converts in microseconds, so Rust's own process startup dominates
its number; end to end it is 700× faster.

‡ docling's side is always a warm in-process conversion (imports and models
loaded). docling.rs's is warm too for the PDF (pipeline loaded once), but for
the declarative formats it is **the whole CLI process, startup included** —
the script has no warm mode for them and says so in its output (`[rust incl.
startup]`). The column therefore understates Rust on those rows; the CSV one
shows by how much.

Declarative formats hold 19–32 MB against docling's 950–990 MB (it imports
torch even for them) and finish 130–700× sooner end to end; the PDF peaks at
0.30 GB against 2.4 GB and converts 21× faster end to end. A leaner docling
install narrows it: with torch's CPU-only wheel and onnxruntime beside it,
docling holds 0.31–0.34 GB on the declarative formats and 1.4 GB on the PDF,
whose warm conversion then takes 4.6× docling.rs's time. Where the time
goes, and what was measured not to help:
[`docs/PERFORMANCE.md`](./docs/PERFORMANCE.md#where-the-time-goes).

### Independent benchmark: EvalMatch

[EvalMatch](https://evalmatch.com/tasks/parse) measures PDF parsers on one Parse
suite, docling.rs v2.100.1 among them: a warm process, CPU only, with the
default layout, table and OCR models. Of the parsers that pass 90 % or more of
their checks it is the fastest and the only free one (EvalMatch's own routers,
which pick among the parsers, aside).

| Engine (EvalMatch Parse, 2027-01-01) | Checks passed | p50 | $/1k, effective |
|---|---|---|---|
| StrictParse v1.2 | 10/11 (91%) | 2,440 ms | 2.10 |
| Unstructured.io, hosted | 10/11 (91%) | 2,127 ms | 11.00 |
| **docling.rs v2.100.1, CPU** | **9/10 (90%)** | **380 ms** | 0.00 |
| Kreuzberg v4.10 | 8/9 (89%) | **6 ms** | 0.00 |
| IBM Docling (Python) | 8/9 (89%) | 789 ms | 0.00 |
| PyMuPDF4LLM, CPU | 10/12 (83%) | 491 ms | 0.00 |
| Datalab Marker (cloud) | 9/11 (82%) | 4,243 ms | 5.78 |
| Reducto extract | 9/11 (82%) | 2,149 ms | 15.56 |
| LlamaParse agentic | 9/11 (82%) | 2,949 ms | 23.33 |

These are EvalMatch's numbers on their hardware, and the suite has grown since
they first ran it, so engines stand at different check counts. The setup and
the first run (8/9 at 247 ms on 9 documents) are in
[`docs/PERFORMANCE.md`](./docs/PERFORMANCE.md#independent-benchmark-evalmatch-parse-dec-2026).

## Integration — using docling.rs from your language

One engine, several front doors, the same options and outputs everywhere.

| You write… | Use | Install |
|---|---|---|
| Rust | the [`docling`](./crates/docling/README.md) crate | `cargo add docling` |
| a shell / CI job | the [`docling-rs` CLI](./crates/docling-cli/README.md), batch mode included | release binaries · `cargo install docling-cli` · `ghcr.io/docling-project/docling-rs` |
| anything that speaks HTTP | [`docling-serve`](./crates/docling-serve/README.md), OpenAPI 3.1 | `ghcr.io/docling-project/docling-rs-serve` · `cargo install docling-serve` |
| Node.js / Bun / Electron | [`docling.rs`](./crates/docling-node/README.md), an N-API addon | `npm i docling.rs` (`docling.rs-cuda`) |
| Python | [`docling-rs`](./crates/docling-py/README.md): docling's, MarkItDown's, Marker's and MinerU's APIs | `pip install docling-rs` (`docling-rs-cuda`) |
| LangChain / LlamaIndex | [`DoclingLoader`](./crates/docling-py/README.md#langchain) (langchain-docling's API) · [`DoclingReader`](./crates/docling-py/README.md#llamaindex) (llama-index-readers-docling's API) | `pip install langchain-docling-rs` · `pip install llama-index-readers-docling-rs` |
| the browser / Tauri / a PWA | [`docling.rs-wasm`](./crates/docling-wasm/README.md), fully client-side | `npm i docling.rs-wasm` |
| Kotlin | [`docling-kt`](./crates/docling-kt/README.md): coroutines, progress as a `Flow`, typed options | built from source (not on Maven Central yet) |
| C, C++, C#, Go, Java, Swift, Zig | [`docling-ffi`](./crates/docling-ffi/README.md): one `docling.h` | release archives `docling-ffi-<tag>-<target>` |

**Rust** when you're already in Cargo; the **CLI** for scripts and batch jobs;
**serve** when several services share one warm pipeline; **Node / Python**
in-process; **wasm** when the document must not leave the user's machine;
**FFI** for anything that can call C.

## Rust API

```rust
use docling::{DocumentConverter, SourceDocument};

let converter = DocumentConverter::new();
let result = converter.convert(SourceDocument::from_file("input.md")?)?;

println!("{}", result.document.export_to_markdown()); // Markdown
println!("{}", result.document.export_to_json());     // docling DoclingDocument JSON
```

Every conversion knob is one serializable struct, `docling::ConvertOptions`,
filled the same way by every surface ([`docs/OPTIONS.md`](./docs/OPTIONS.md)).
The [library guide](./crates/docling/README.md) covers the output formats,
error handling, chunking, image extraction, streaming, OCR, the PDF switches,
the remote VLM pipeline and registering your own backends (#680). `2.x` is a
rolling series — a minor release may change the Rust API — so pin an exact
version (`docling = "=2.x.y"`); the guide says what is held stable.

## HTTP conversion API — `docling-rs serve`

[`docling-serve`](./crates/docling-serve/README.md) exposes the converter over
HTTP with one warm PDF/image pipeline shared across requests (repeat PDFs skip
the model load), streamed Markdown, batches, ZIP inputs, async jobs, an
interactive test form at `GET /` and an OpenAPI 3.1 description at
`GET /openapi.yaml`. It also serves Python docling-serve's routes, so Open
WebUI, n8n, Dify and LangChain clients work unchanged.

```bash
docker run -p 127.0.0.1:5001:5001 ghcr.io/docling-project/docling-rs-serve
curl -F file=@paper.pdf localhost:5001/v1/convert                # Markdown
curl -F file=@report.docx 'localhost:5001/v1/convert?to=json'    # docling JSON
curl -F file=@a.pdf -F file=@b.docx localhost:5001/v1/convert    # a batch
```

Request options, server flags, async jobs, the docling-serve routes and the
Open WebUI setup: [`crates/docling-serve/README.md`](./crates/docling-serve/README.md);
containers and sizing: [`docs/DEPLOYMENT.md`](./docs/DEPLOYMENT.md).

## MCP server — `docling-rs mcp`

`docling-rs mcp` is a [Model Context Protocol](https://modelcontextprotocol.io)
server in the default `docling-rs` binary and image. Agents get MarkItDown's
`convert_to_markdown(uri)` tool — same name and contract, so a
`markitdown-mcp` setup switches by changing the command — plus
`convert(uri, to, images, options)` and `list_input_formats()`; with
`--allow-write DIR`, `convert_batch` converts a folder into files under `DIR`
and answers with a summary.

```json
{
  "mcpServers": {
    "docling": { "command": "docling-rs", "args": ["mcp", "--root", "/Users/me/Documents"] }
  }
}
```

```bash
claude mcp add docling -- docling-rs mcp --root ~/Documents     # Claude Code
uvx docling-rs-mcp --root ~/Documents                           # the same server from PyPI
```

For Claude Code, Codex, Copilot CLI, Gemini CLI, Cursor, Droid and opencode
there is also a [plugin](./plugin/README.md): this server plus two skills that
teach the agent the command line and the APIs. In Claude Code:

```bash
claude plugin marketplace add docling-project/docling.rs --sparse .claude-plugin plugin
claude plugin install docling-rs@docling-rs
```

Local reads stay under `--root`; URLs need `--allow-url-fetch`. Listed in the
[official MCP registry](https://registry.modelcontextprotocol.io/v0/servers?search=io.github.docling-project/docling-rs).
The PyPI launcher, Docker, Streamable HTTP (`--http`), the security model and memory
behaviour:
[`crates/docling-cli/README.md`](./crates/docling-cli/README.md#mcp-server--docling-rs-mcp).

## RAG subsystem

[`crates/docling-rag`](./crates/docling-rag/README.md) keeps a document
library searchable: it watches **collections** — server folders and Google
Drive folders — converting every new or changed file with docling.rs,
embedding the chunks (Ollama, any OpenAI-compatible API, Gemini, a local
ONNX model) into SQLite, PostgreSQL, MongoDB or Pinecone, and dropping what
is deleted. A **web app** embedded in the server sets it all up from the
browser — settings with a connection test, Drive accounts, collections with
live progress, a document browser for 100k+ documents — and searches it:
hybrid, multi-query and HyDE retrieval with an optional LLM rerank, and a
**chat** whose answers cite their passages. A REST API, a WebSocket event
stream and signed webhooks for everything else; secrets sealed at rest.

```bash
docker run -d -p 127.0.0.1:8080:8080 -v rag-data:/data -v ~/Documents:/library:ro \
  -e RAG_API_KEYS=change-me -e RAG_MASTER_KEY="$(openssl rand -base64 32)" \
  ghcr.io/docling-project/docling-rs-rag        # then http://localhost:8080
```

Compose setups — a fully local library (PostgreSQL + Ollama), one SQLite
container, managed services: [`examples/docker-compose/rag/`](./examples/docker-compose/rag/).

## In the browser — `docling-wasm`

The declarative converters and the PDF text layer compile to WebAssembly:
`npm i docling.rs-wasm`, then `convert(bytes, filename, to)` runs **fully
client-side** — no server, a ~6.2 MB gzipped module, optional in-browser OCR.
Details and the demo page: [`crates/docling-wasm`](./crates/docling-wasm/README.md).

## Node.js, Python, Kotlin and C

- **Node.js / Bun** — [`docling.rs`](./crates/docling-node/README.md) on npm, a
  prebuilt N-API addon: sync and async conversion, streaming, chunking, ZIP
  batches, a warm `Pipeline`.
- **Python** — [`docling-rs`](./crates/docling-py/README.md) on PyPI
  (`docling-rs-cuda` for NVIDIA): docling's `DocumentConverter` with a genuine
  docling-core `DoclingDocument`, MarkItDown's, Marker's and MinerU's APIs, and
  the LangChain, LlamaIndex, AutoGen and Microsoft Agent Framework
  integrations.
- **Kotlin** — [`docling-kt`](./crates/docling-kt/README.md), a coroutine API over
  the C ABI for JDK 17+.
- **C ABI** — [`docling-ffi`](./crates/docling-ffi/README.md): one library and
  one `docling.h` for C, C++, C#/.NET, Go, Java, Swift and Zig, prebuilt in
  every published release.

## Deploy in a container

| Image | What it is |
|---|---|
| [`ghcr.io/docling-project/docling-rs-serve`](https://github.com/docling-project/docling.rs/pkgs/container/docling-rs-serve) | the HTTP API, models baked in (`linux/amd64`, `linux/arm64`, `linux/s390x`) |
| [`ghcr.io/docling-project/docling-rs`](https://github.com/docling-project/docling.rs/pkgs/container/docling-rs) | the CLI, entrypoint `docling-rs`, working directory `/data` (the same three) |
| [`ghcr.io/docling-project/docling-rs-rag`](https://github.com/docling-project/docling.rs/pkgs/container/docling-rs-rag) | the RAG server and its web app ([RAG subsystem](#rag-subsystem)), port 8080, state in `/data` (`linux/amd64`, `linux/arm64`) |
| `…-serve-cuda` · `…-rs-cuda` · `…-rag-cuda` | the same on CUDA 13 + cuDNN 9 (`linux/amd64`) |

Compose files (standalone, Caddy TLS, CUDA), environment variables, sizing
and observability: [`docs/DEPLOYMENT.md`](./docs/DEPLOYMENT.md).

## Getting the ML models

The PDF/image pipeline needs ONNX models — RT-DETR layout, PP-OCR, and
TableFormer — and audio needs Whisper. `download_dependencies.sh` fetches
them from this repository's
[releases](https://github.com/docling-project/docling.rs/releases) into
`./.models`, where every surface looks (`--cli`: beside a cargo-installed
binary instead):

```bash
scripts/install/download_dependencies.sh                       # from a checkout
curl -fsSL https://raw.githubusercontent.com/docling-project/docling.rs/master/scripts/install/download_dependencies.sh | sh         # anywhere
```

`docling-rs doctor` shows which models it finds, where it looked and what is
still missing. Every asset and option (ASR presets, enrichment models, NER for PII
redaction, INT8, fonts), GPU execution providers and the environment
overrides: [`docs/MODELS.md`](./docs/MODELS.md). IBM Z and other targets
without a prebuilt ONNX Runtime: [`docs/IBMZ.md`](./docs/IBMZ.md).

## Contributing

Bug reports and pull requests are welcome — see
[CONTRIBUTING.md](./CONTRIBUTING.md) for the build and test commands, the
conformance workflow, and the conventions a change is expected to follow.

## Supporting the project

docling.rs is free and MIT-licensed. If it saves you or your company time, you
can support its maintainer, [Artem Kustikov](https://github.com/artiz), through
[GitHub Sponsors](https://github.com/sponsors/artiz) or
[Buy Me a Coffee](https://buymeacoffee.com/artiz_dev), once or monthly. The
money goes to the maintainer's work on docling.rs, not to the upstream docling
project. For a company in the [Open Source Pledge](https://opensourcepledge.com/),
a payment with no strings attached is the kind its members report.

## License

MIT, matching upstream docling.

The CID → Unicode tables in
[`crates/docling-pdf/data/mapping-resources-pdf/`](./crates/docling-pdf/data/mapping-resources-pdf/)
are Adobe's, under the BSD-3-Clause
[`LICENSE.txt`](./crates/docling-pdf/data/mapping-resources-pdf/LICENSE.txt)
there. The native builds compile them in (docling-pdf's `cid-collections`
feature), so the published binaries carry that licence as
`LICENSE-mapping-resources-pdf.txt`: the CLI and FFI archives and the Node.js
packages next to the binary, the wheels in their `.dist-info/licenses/`
(maturin includes `crates/docling-py/LICENSE-*`), the container images in
`/usr/share/doc/docling.rs/`, and `install.sh` in its prefix. The wasm package
and demo leave the tables out. A binary you build and redistribute yourself
with the feature on needs the licence beside it too.

The glyph-name tables are Adobe's as well. The
[Adobe Glyph List](./crates/docling-pdf/data/adobe-glyph-list/) (BSD-3-Clause)
is compiled into the native builds by docling-pdf's `glyph-list` feature, and
the Symbol / ZapfDingbats encodings and standard-14 metrics in
`symbol_fonts.rs` / `std14.rs` are derived from Adobe's Core 14 AFM files,
which every build of the PDF text parser contains. One notice,
[`LICENSE.txt`](./crates/docling-pdf/data/adobe-glyph-list/LICENSE.txt),
covers both and travels as `LICENSE-adobe-glyph-list.txt` in the same places
— plus the wasm package and the demo site, which leave the list out but carry
the AFM-derived tables.

The web pages — the browser demo, docling-serve's page and the docling-rag
app — are set in [Jost](https://github.com/indestructible-type/Jost), under
the SIL Open Font License 1.1. Subset files of it sit beside each page's
source with the licence (`crates/docling-wasm/www/fonts/`,
`crates/docling-serve/src/fonts/`, `crates/docling-rag/web/src/fonts/`), and
whatever serves a page carries both: docling-serve at `/fonts/jost.woff2` and
`/fonts/OFL.txt`, docling-rag inside its one page, the demo site as files. No
page asks another host for a font.

The browser demo's Markdown preview uses [marked](https://github.com/markedjs/marked)
(MIT) and [DOMPurify](https://github.com/cure53/DOMPurify) (Apache-2.0 or
MPL-2.0), vendored with their licences in
[`crates/docling-wasm/www/vendor/`](./crates/docling-wasm/www/vendor/); the
docling-rag app bundles the same two into its page.
