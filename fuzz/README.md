# Fuzzing (`fuzz/`)

Standalone, pure-Rust (`ort`-free) `cargo-fuzz` harness and `proptest` invariant
suites for `docling.rs`.

## Isolation

- `fuzz/Cargo.toml` declares its own `[workspace]`, so root `Cargo.toml` is
  untouched and `cargo test`, `clippy`, the MSRV job, crates.io publishing, and
  `release.sh` never see `fuzz/` or require a nightly toolchain.
- `fuzz/Cargo.lock` is gitignored and seeded from the root `Cargo.lock` by
  `scripts/fuzz/run_all.sh` so targets always fuzz the exact dependency
  versions shipped by `docling.rs` without going stale on release bumps.
- Uses `default-features = false` on `docling` and `docling-pdf` so builds stay
  fast with zero ONNX Runtime downloads.
- No corpora, artifacts, logs, or build outputs are committed to git (only tiny
  curated seeds in `fuzz/seeds/` and dictionaries in `fuzz/dictionaries/`).

## Prerequisites

- **Fuzz targets (`cargo-fuzz`):**
  ```bash
  rustup toolchain install nightly
  cargo install cargo-fuzz
  ```
- **Unit & `proptest` suites only:** stable Rust is enough:
  ```bash
  ./scripts/fuzz/run_all.sh --proptest-only
  # or manually (seeding fuzz/Cargo.lock from root first):
  cp Cargo.lock fuzz/Cargo.lock
  cargo test --manifest-path fuzz/Cargo.toml --lib --tests --release
  ```

## Quick Start (Prerelease Pass)

Run all 13 `cargo-fuzz` targets plus the unit and `proptest` suites with a fixed
per-target budget (default `30` seconds):

```bash
./scripts/fuzz/run_all.sh 60
```

Common options:

| Command | Description |
| :--- | :--- |
| `./scripts/fuzz/run_all.sh --list` | Print all 13 target names |
| `./scripts/fuzz/run_all.sh --build-only` | Check for target compile drift without fuzzing |
| `./scripts/fuzz/run_all.sh --targets pdf_text_layer,ooxml_docx 60` | Run a subset of targets |
| `./scripts/fuzz/run_all.sh --jobs 4 120` | Opt-in multi-worker libFuzzer (`-fork=4`) |
| `./scripts/fuzz/run_all.sh --timeout 60 120` | Override per-input timeout in seconds (default: `30`s) |
| `./scripts/fuzz/run_all.sh --proptest-only` | Run only `fuzz/` unit + `proptest` suites |
| `./scripts/fuzz/run_all.sh --no-proptest 60` | Skip `fuzz/` unit + `proptest` suites |
| `./scripts/fuzz/run_all.sh --cmin 60` | Prune corpora with `cargo +nightly fuzz cmin` after fuzzing |

Notes:
- `run_all.sh` defaults to single-process (`--jobs 1`), stops a target on its
  first crash, continues running the remaining targets, prints a summary table
  with copy-paste repro/minimize commands, and exits non-zero if anything fails.
- All `DOCLING_RS_*` environment variables are unset before running because
  `docling.rs` caches them in process-global `OnceLock`s; this ensures
  default-config allocation, timeout, and sanitization behavior is tested.
- On each run, local working corpora under `fuzz/corpus/<target>/` are seeded
  from `fuzz/seeds/<target>/` (without overwriting mutated files) and from
  matching `<= 128 KiB` fixtures under `tests/data/`. Before fuzzing, a quick
  dry pass drops any synced `tests/data/` fixture that exceeds `5`s under ASan
  (or `--timeout`, if smaller) so slower machines do not stall on heavy seeds.
- Throughput under ASan is typically tens to a few hundred executions per
  second (and ~1–5 exec/s for PDF rendering), so a default 30s pass is a smoke
  run over the seeds and shallow mutations (~hundreds to a few thousand inputs
  per target), not an exhaustive fuzzing campaign. Use larger budgets (minutes
  to hours) for deeper bug hunting.
- `PROPTEST_CASES` overrides the property test case count (default `128`).
- Logs are written to `fuzz/logs/<run-id>/` and new crash/timeout/OOM inputs
  are moved to `fuzz/artifacts/<target>/`.

## Targets

All targets cap inputs at `128 KiB` (`MAX_INPUT_BYTES`) and reject empty or
oversized inputs via `Corpus::Reject`. Multiplexed targets consume one leading
selector byte (`byte % variant_count`) via `ByteReader`.

| Target | Formats / APIs & Selector Byte | Dictionaries |
| :--- | :--- | :--- |
| `pdf_text_layer` | Raw PDF: `try_pdf_repairs`, `DocumentConverter` (`TextLayerOnly::On`) | `pdf.dict`, `utf8_hostile.dict` |
| `pdf_render_and_heif` | `0`: `PdfDocument::open` + `render_pages(page 1, 0.5)`; `1`: `heif::decode(512)`; `2`: `walk_pages(page 1)` | `pdf.dict`, `utf8_hostile.dict` |
| `ooxml_docx` | Raw DOCX | `xml_ooxml.dict`, `utf8_hostile.dict` |
| `ooxml_pptx_xlsx` | `0`: PPTX; `1`: XLSX | `xml_ooxml.dict`, `utf8_hostile.dict` |
| `legacy_ole2_binary` | `0`: DOC; `1`: PPT; `2`: XLS; `3`: MSG (`InputFormat::Email`) | `utf8_hostile.dict` |
| `odf_containers` | `0`: ODT; `1`: ODS; `2`: ODP | `xml_ooxml.dict`, `utf8_hostile.dict` |
| `rtf_and_epub` | `0`: RTF; `1`: EPUB | `rtf.dict`, `html_mhtml.dict`, `utf8_hostile.dict` |
| `html_and_mhtml` | `0`: HTML; `1`: MHTML | `html_mhtml.dict`, `utf8_hostile.dict` |
| `markdown_asciidoc_vtt_csv` | `0`: Markdown; `1`: AsciiDoc; `2`: WebVTT; `3`: CSV; `4`: reStructuredText; `5`: Org; `6`: DocBook | `markdown.dict`, `utf8_hostile.dict` |
| `email_and_zip_archive` | `0`: `.eml` MIME; `1`: `.zip` via `convert_archive_merged` (`ArchiveLimits`) | `html_mhtml.dict`, `utf8_hostile.dict` |
| `core_json_doctags_chunker` | `0`: `JsonDocling`; `1`: `DocTags`; `2`: `XmlDoclang` (`.dclg`); `3`: `Dclx` (`.dclx`) + `PatternDetector` redaction | `xml_ooxml.dict`, `utf8_hostile.dict` |
| `image_decode_and_resize` | Raw image: `image_dpi::resolution`, `heif::decode`, `image` + ICC/EXIF (`30_000` px / `256 MiB` caps), `fast_image_resize`, `ocr_prep` | `image.dict`, `utf8_hostile.dict` |
| `hf_tokenizer_chunker` | `0`: Markdown + `HybridChunker`; `1`: `JsonDocling` + `HybridChunker`; `2`: direct `count_tokens` (`tests/data/chunks/tokenizer.json`) | `markdown.dict`, `utf8_hostile.dict` |

Note: `djvu` is intentionally deferred until an upstream panic in `djvu-rs`
render decoding is resolved (`matyushkin/djvu-rs#1076`).

## Shared Oracles (`fuzz/src/oracles.rs`)

Typed `Err(ConversionError)` rejections are accepted for malformed inputs; only
`ConversionError::Panic`, sanitizer failures, timeouts, OOMs, and oracle
violations fail a target.

1. **No backend panics:** explicit assertion that `convert` never returns `Err(ConversionError::Panic(_))`.
2. **Full export chain:** `export_to_markdown()`, `export_to_html()`, `export_to_json()`.
3. **Hyperlink XSS safety:** rejects live `javascript:`, `vbscript:`, or `data:` links (and percent-encoded colon variants) in exported Markdown and HTML.
4. **JSON round-trip:** re-parses exported JSON (when `<= 2 MiB`) to catch serializer/deserializer asymmetry or cycles.
5. **Chunkers:** runs `HierarchicalChunker` and `HybridChunker` (`SimpleWhitespaceTokenizer`).
6. **Output amplification bound:** caps exported Markdown and HTML at `max(input_len * 2_000, 8 MiB)`.

## Reproducing & Minimizing Findings

When a target produces an artifact under `fuzz/artifacts/<target>/`:

```bash
# Reproduce
cargo +nightly fuzz run --fuzz-dir fuzz <target> --sanitizer address --release fuzz/artifacts/<target>/<artifact>

# Minimize
cargo +nightly fuzz tmin --fuzz-dir fuzz <target> --sanitizer address --release fuzz/artifacts/<target>/<artifact>
```

For multiplexed targets, strip the leading selector byte (`tail -c +2`) to get
the raw document payload when turning the minimized input into a permanent unit
test in `crates/docling/tests/suite/`.

## Optional Coverage Export

With `llvm-tools-preview` installed on nightly (`rustup component add llvm-tools-preview --toolchain nightly`):

```bash
cargo +nightly fuzz coverage --fuzz-dir fuzz <target> fuzz/corpus/<target> --sanitizer none
```

`profdata` output is written under `fuzz/coverage/<target>/` (gitignored).
