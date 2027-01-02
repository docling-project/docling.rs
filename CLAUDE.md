# CLAUDE.md — working notes for AI-assisted sessions

Rust port of [docling](https://github.com/docling-project/docling): document
conversion (PDF/Office/HTML/audio/video/…) to Markdown / docling-JSON / DCLX,
measured against upstream Python docling as the reference — not bound to
reproduce it byte for byte (see "Conformance & fixtures").

## Workflow rules

- **Every commit must be signed off by the author.** End each commit message
  with `Signed-off-by: name <email>`.
- **Releases are automatic on merge; only the `fix:` prefix matters.** CI
  (`scripts/ci/bump_version.sh`): a merge whose commits are all
  `fix:`/`perf:`/`revert:` cuts a patch (0.49.0 → 0.49.1); **any other
  commit** — whatever its prefix — bumps the 0.x "major" (0.49.0 → 0.50.0).
  So prefix bug fixes `fix(scope): …` and don't worry about the rest.
  Docs/CI-only merges still release nothing (release.sh only fires when a
  publishable crate's source changed — the bindings included: docling-py's
  `python/` and `src/`, docling-node's, docling-wasm's, docling-ffi's, since
  PyPI / npm / the binaries publish them from the tag). No automatic semver-major: majors are
  cut by hand (`force_version` dispatch input) — v1.0.0 marks the breaking
  `.models/` asset-dir rename. ci.yml bumps the version and tags it, builds
  nothing and cuts no GitHub Release; **everything is published by hand**,
  for a tag the maintainer picks: `gh workflow run release.yml` (the newest
  `vX.Y.Z` tag; `-f tag=vX.Y.Z` for another) first cuts the GitHub Release
  for the tag (notes from the tags, `scripts/ci/release_notes.sh` — the
  Releases page thus lists what was published, not every merge), then
  dispatches `crates-publish.yml` (the crates, in dependency
  order), `pypi-publish.yml` (`docling-rs` + `docling-rs-cuda`,
  the `docling-rs-mcp` launcher, then the MCP catalogs), `npm-publish.yml`
  (`docling.rs`, the platform packages, `docling.rs-cuda`,
  `docling.rs-wasm`), `docker-publish.yml` (GHCR) and `cli-binaries.yml` (the
  release's CLI/FFI assets), waits for them and marks the release latest
  (install.sh takes the newest release that has its binary; the asset-only
  `npm-cuda-v*` / `models-v*` releases are created `--latest=false`, #707).
  Each also runs alone (`-f
  tag=vX.Y.Z`) to repair a failed channel. The release job also comments
  "Shipped in vX.Y.Z" on every issue the release's commits and merged PRs
  reference (`scripts/ci/release_issue_comments.sh`: `Closes/Refs #NN` in
  commit messages and PR descriptions, GitHub's own PR→issue links) — one
  more reason to put `Closes #NN` / `Refs #NN` in the commit message. A release per merge outgrew PyPI's
  10 GiB per-project limit (v2.22.0 failed half-way);
  `scripts/ci/pypi_room.py` refuses an upload that would not fit.
- Claude Web: **Never open pull requests on `artiz/docling.rs`.** Push a `claude/<topic>`
  branch and hand back a compare link
  (`https://github.com/docling-project/docling.rs/compare/master...artiz:docling.rs:<branch>?expand=1`);
  the maintainer opens/merges PRs themself (usually into the upstream
  `docling-project/docling.rs`; `artiz/docling.rs` is their working fork).
- One feature = one branch off fresh `origin/master`. Don't stack unrelated
  work.
- Issue numbers (`#80`, `#138`, …) refer to `docling-project/docling.rs`
  issues; reference them in commit messages — `Closes #NN` when the
  change fully resolves the ticket (GitHub then auto-closes it on merge),
  `Refs #NN` for partial/related work.
- **Slack notifications** (when the Slack MCP connector is available): post to
  **#claude-code** (channel ID `C0BKAHN0BSM`) when (a) a question blocks the
  work and needs the maintainer's answer, (b) a long task finishes — include
  the outcome and the compare link, (c) idle/bored — the queue is empty;
  suggest what to pick up next. Keep it to these events; don't narrate
  routine progress there.

## Workspace map

| Crate | What it is |
| --- | --- |
| `crates/docling-core` | `DoclingDocument` model, Markdown/JSON/DCLX serializers, `MarkdownStreamer`, chunkers; `tree::ItemTree` — docling's item tree a backend can hand the JSON export when the flat nodes cannot express upstream's structure (HTML via `html_tree.rs`, DOCX via `docx_tree.rs`), and — opted in with `ItemTree::doclang` (LaTeX, #884) — the DocLang export too (`doclang_tree.rs`, docling-core's serializer ported over the tree; verify with docling-core's `export_to_doclang()` of our JSON) |
| `crates/docling` | `DocumentConverter` (format routing), declarative backends (`src/backend/`), streaming (`src/stream.rs`), video (`src/video.rs`) |
| `crates/docling-pdf` | ML pipeline: lopdf object model + pure-Rust page renderer (`render/`) / raster (`raster/`) + RT-DETR layout + TableFormer + PP-OCRv3 + enrichment (`ml` feature; pdfium only behind the opt-in `pdfium` feature); pure-Rust text-layer path compiles for wasm without it |
| `crates/docling-onnx` | Shared ONNX Runtime execution-provider selection (`DOCLING_RS_EP`, `cuda`/`tensorrt`/`directml`/`coreml`/`xnnpack` features) and the one `session_builder()` every session starts from (`load-dynamic` feature, #504: ORT `dlopen`ed at run time — `ORT_DYLIB_PATH`, `.models/onnxruntime/`, search path — for s390x and self-built runtimes) for docling-pdf/docling-asr/docling-rag |
| `crates/docling-asr` | ASR: symphonia decode (audio + video containers) → Whisper (log-mel → ONNX encoder/decoder), or the `parakeet_tdt_0.6b_v3` preset (#508: NeMo 128-mel → FastConformer encoder → TDT greedy decoding, Silero VAD spans; a port of onnx-asr) |
| `crates/docling-cli` | `docling-rs` binary (also `serve` subcommand behind `--features serve`); its lib target holds the MCP server (`mcp.rs`, `docling-rs mcp`) so the Python wheel links the same one. `completions.rs` generates the shell scripts from the `HELP` text, so a new flag is an entry there (two spaces end its head; `a\|b\|c` lists its values) — the tests fail on a parser flag the help lacks. `doctor.rs` lists models through `docling::model_inventory` / `optional_model_inventory` / `asr_model_inventory`: a new model goes into one of them |
| `crates/docling-serve` | axum HTTP conversion API (+ Dockerfile with ffmpeg) |
| `crates/docling-py` / `docling-node` / `docling-wasm` | pyo3 / napi-rs / wasm-bindgen bindings — **node and wasm are ordinary workspace members; only docling-py sits outside the workspace and builds from its own directory (maturin)**; `python/docling_rs/markitdown.py`, `python/docling_rs/marker/` and `python/docling_rs/mineru/` are the MarkItDown-, Marker- and MinerU-compatible facades (`docs/MARKITDOWN.md`, `docs/MARKER.md`, `docs/MINERU.md`; numbers from `scripts/conformance/markitdown_compare.py` / `marker_compare.py` / `mineru_compare.py`); `crates/docling-py/mcp` is the pure-Python `docling-rs-mcp` launcher (`uvx docling-rs-mcp`; catalog metadata: `server.json`, the MCP bundle attached to releases `crates/docling-py/mcp/mcpb/`, `glama.json`, `docs/MCP_REGISTRIES.md`) |
| `crates/docling-kt` | Kotlin/JVM binding over `docling-ffi` through JNA (coroutines, `Flow` progress, typed option builder). A Gradle project, not a crate: `DOCLING_FFI_LIB=…/libdocling_ffi.so ./gradlew test`, held to the Rust suite's `expected/` files (`kotlin.yml`); not published |
| `crates/docling-rag` | RAG subsystem (embedder, store, web UI) |
| `plugin/` | The coding-agent plugin (not a crate): the `uvx docling-rs-mcp` server and two Agent Skills in Claude Code's layout, which Codex, Copilot CLI and Droid read too; `.claude-plugin/marketplace.json` lists it. No `version` on purpose — updates follow the commit. A renamed CLI/MCP flag must be renamed in the skills: `crates/docling-cli/tests/agent_plugin.rs` |

## Build & test

```bash
cargo test --lib --tests -p docling-core -p docling -p docling-asr -p docling-serve -p docling-pdf
cargo clippy --all-targets  <same -p list>          # keep it warning-free
# (CI lints examples too — `--all-targets`, not just `--lib --tests --bins`.)
cargo fmt --all
cargo check -p docling --no-default-features --features pdf-text \
  --target wasm32-unknown-unknown --locked           # the wasm CI gate
cargo test -p docling --no-default-features --features metafile --lib \
  -- stream:: metafile::                             # streaming + EMF/WMF without `pdf` (#1429)
(cd crates/docling-py && cargo check)               # pyo3 binding (outside the workspace)
pipx run ruff==0.17.8 check crates/docling-py      # the Python lint gate (version: ci.yml RUFF_VERSION; rules: crates/docling-py/ruff.toml)
cargo test -p docling-pdf --features pdfium --lib raster:: pdfium_backend::  # the pdfium oracle tests (need .pdfium/lib)
```

- Prefer `--lib --tests` over bare `cargo test`: it skips example binaries,
  each of which statically links onnxruntime (~0.3–5 GB of `target/` churn).
- Dependencies build optimized in dev and test (`[profile.dev.package."*"]
  opt-level = 2`, root `Cargo.toml`); the workspace's own crates do not. The
  tests convert real documents, and unoptimized image decoding, PNG encoding
  and rasterizing was most of their time (the `docling` test binaries: 478 s
  → 126 s). A change to that profile needs the CI cache generation bumped
  (`cargo-v3-` in the workflows): a cache key that hits exactly is never
  saved again.
- **Disk discipline (remote container!):** `target/debug` balloons past 15 GB.
  When "No space left on device" hits, delete `target/debug/examples`,
  `target/debug/incremental`, oldest `target/debug/deps` files — deletes work
  even at 0 free. `CARGO_INCREMENTAL=0` helps. Old rustup toolchains and
  `~/.cargo/registry/cache` are also safe to drop. Every `cargo test` rebuild
  leaves the previous test binary behind as a differently-hashed
  `target/debug/deps/<crate>-<hash>` (500–650 MB each for the ML crates); only
  the newest hash per stem is live, the rest is the first thing to delete.
- A test that needs a cargo feature says so (#1428): `#[cfg(feature = "pdf")]`
  on the test (`convert_streaming`, `Pipeline`, `WarmPipeline`, a rasterized
  metafile), `preserve-order` around a JSON field-order assertion, and
  `required-features` on a `[[test]]` target that cannot build without one.
  CI's `no-default-features` job runs `cargo test --no-default-features` for
  `docling-core` and `docling` to hold it.
- Tests run with CWD = the crate dir, but shared fixtures and runtime assets
  live at the **repo root**. Resolve fixtures via
  `Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")` and gate asset-needing
  tests with a skip (see `crates/docling/tests/scanned.rs::ml_stack_ready`,
  `crates/docling/src/video.rs::asr_models_ready`) — CI without models
  must stay green.

## Runtime assets & env

- `.models/` (repo root): layout, TableFormer, OCR (rec pairs + the optional
  `ocr_det.onnx` text detector, #429), ASR (`.models/asr/`,
  presets in subdirs), enrichment, embedder. No native PDF library: page
  count, geometry, `/Rotate` and links come from lopdf (`pdf_meta.rs`), the
  text layer from `textparse`, the model images from the pure-Rust page
  renderer (`render/` — tiny-skia paths, embedded/host fonts, shadings,
  patterns, images, and — unlike the shim, #1440 — soft masks and
  transparency groups, `DOCLING_RS_RENDER_TRANSPARENCY=0` flattens them;
  otherwise measured against the shim) and, for image-only pages
  (scans), from `raster/` byte-identical to pdfium
  (`DOCLING_RS_SCAN_RASTER=pdfium` disables it), so `.models/` alone converts
  every PDF. Development oracles: the docling-parse shim
  `.docling-parse/lib/libdparse_render.so` (`download_dependencies.sh
  --with-docling-parse`; `DOCLING_RS_RENDERER=docling-parse` — what the
  conformance scripts run) and pdfium `.pdfium/lib/libpdfium.so`
  (`libpdfium.dylib` on macOS, #298/#299; only a build with docling-pdf's
  opt-in `pdfium` feature loads it — `DOCLING_RS_RENDERER=pdfium`, a file
  lopdf cannot read, the raster/object-model oracle tests).
  Fetch: `scripts/install/download_dependencies.sh`.
- Resolution is CWD-relative, then `$DOCLING_RS_MODELS_DIR` for `.models/…`
  paths (#285 — whole-dir override keeping the engine's own selection logic,
  e.g. the OCR en/ch pair; the py bindings point it at their cache), then
  exe-dir fallback; env overrides: `PDFIUM_DYNAMIC_LIB_PATH` (`pdfium` feature),
  `DOCLING_OCR_DET_ONNX` (text detector; its boxes are the recognizer's line
  crops inside layout regions since #570 — missing → the ink-projection strips
  and no text outside the regions), `DOCLING_RS_OCR_DET_MAX_SIDE` (cap on the
  detector input's longer side; default 2000 = RapidOCR's `max_side_len`,
  #570; `0` = uncapped, 960 = the pre-#570 PaddleOCR budget),
  `DOCLING_RS_OCR_DET_BUDGET` (#945; `auto` default — a scanned page's
  render's detector input is budgeted to its own text size,
  `ocr_det::scan_budget`: the 25th-percentile projection line height kept
  at 20 px, the full cap for small print (FUNSD), never under 960; image
  inputs and `--ocr-scale` resamples stay at the cap | `full` = always the
  cap),
  `DOCLING_RS_OCR_LINES` (#570; `det` default | `projection` = the strips alone),
  `DOCLING_RS_OCR_TEXT_SCORE` (#570; RapidOCR's `text_score`, 0.5 — lines under
  it are dropped; `0` keeps all), `DOCLING_RS_PICTURE_OCR_MIN_SIDE` (#645; 32 —
  the smallest side in px an embedded picture must have for the opt-in
  picture-OCR enrichment `do_picture_ocr` / `--picture-ocr` to read it; the
  text lands on the picture as docling's `description` annotation),
  `DOCLING_RS_PICTURE_OCR_SCALE` (#666; the picture OCR's px per picture
  pixel under the 2000 px cap — `1.0` = RapidOCR's native pixels; unset =
  the image-input rule), `DOCLING_RS_OCR_TEXTLINE_ORIENTATION` (#666; off —
  RapidOCR's 0/180 classifier on the line crops, `.models/ocr_textline_ori.onnx`
  / `DOCLING_OCR_TEXTLINE_ORI_ONNX`; the crops themselves are always
  RapidOCR's since #981 — the detector's rotated rectangle warped upright,
  tall lines turned 90°, never the axis-aligned box, which garbled long
  small-print lines on skewed scans),
  `DOCLING_RS_NER_DIR` (#621; `.models/ner` — the token-classification
  model + `tokenizer.json` + `config.json` the opt-in PII redaction pass
  `redact_pii` / `--redact-pii` reads names, organizations and locations
  with, `download_dependencies.sh --with-ner`; missing → one warning,
  pattern-only), `DOCLING_OCR_REC_ONNX` + `DOCLING_OCR_DICT`
  (the recognizer pair; unset → `.models/ocr_rec_v6.onnx` + `ocr_rec_v6_dict.txt`
  when present (#570, RapidOCR's PP-OCRv6), else the PP-OCRv3 en/ch pair),
  `DOCLING_ASR_{ENCODER,DECODER,VOCAB}` (Whisper), `DOCLING_RS_ASR_VAD`
  (Parakeet's Silero VAD, on when `.models/asr/vad/silero_vad.onnx` exists;
  `off` = the energy-based pause splitter) + `DOCLING_ASR_VAD_ONNX` (its path),
  `DOCLING_FFMPEG` (video frames — ffmpeg is a runtime binary, never a build
  dep), `DOCLING_RS_VIDEO_SCENE_THRESHOLD` / `DOCLING_RS_VIDEO_FRAME_MAX_SIDE` /
  `DOCLING_RS_VIDEO_FRAME_DEDUPE` (#647; the defaults of `video_scene_threshold`
  0.27, `video_frame_max_side` 0 = source size, `video_frame_dedupe` unset —
  frames stream one at a time through the picture-OCR hook, `video_frames=all`
  keeps every distinct cut), `DOCLING_RS_PDF_WORKERS/_THREADS/_INTRA`, `DOCLING_RS_TF_INTRA` (#262),
  `DOCLING_RS_NO_ARENA` (#263; serve and `docling-rs mcp` default it on, and
  the Python / Node / C bindings do through `docling::prefer_no_arena()` — a
  process default the variable overrides, `0` keeping the arena: a converter
  keeps its pipeline warm since #1430, and the arena never shrinks. serve
  and mcp also pin glibc's mmap threshold and trim after each conversion,
  `docling::memory` = `docling_core::memory`, #669; since #871 docling-onnx
  pins it with the ONNX Runtime environment, so every model-loading process
  has it, and the Node/Python/FFI bindings trim after each conversion; the
  TableFormer decoder `decoder_kv_layers.onnx` — `kv_layers.py`'s rewrite of
  `decoder_kv.onnx`, bit-identical — keeps its KV caches in loop-owned
  buffers, `docling_onnx::borrowed_f32`, so no per-step tensor grows;
  under DirectML the decoder session runs on the CPU — the provider
  rejects the graphs' `allowzero=1` Reshapes, and with those cleared it ran
  2.7× slower than the CPU, `docling_onnx::apply_host`; under a CUDA-class provider it steps through
  an `IoBinding` instead — cross tensors bound once, caches left on the
  device, `docling_onnx::device_memory_info`; `DOCLING_RS_TF_IOBINDING`
  `0`/`1` overrides, `1` also on CPU; a refused first bound step falls back
  to the host buffers), the CUDA arena knobs (#842: `DOCLING_RS_CUDA_DEVICE`,
  `DOCLING_RS_CUDA_MEM_LIMIT_MB`, `DOCLING_RS_CUDA_ARENA_EXTEND`
  `next_power_of_two`|`same_as_requested`, `DOCLING_RS_CUDA_ARENA_SHRINK` —
  on: every run hands its arena growth back, `docling_onnx::run` /
  `run_options`, which every session run goes through —
  `DOCLING_RS_CUDA_CONV_ALGO_SEARCH`, `DOCLING_RS_CUDA_CONV_MAX_WORKSPACE`;
  under a CUDA-class provider the page-worker pool and the OCR lanes default
  to one, `docling_onnx::prefers_single_worker`, decided by a probe session
  so an `auto` build without a device keeps its CPU defaults; DirectML,
  #840, takes the same one-worker defaults plus per-page layout and no
  memory pattern, `docling_onnx::is_directml` — named, or `auto` with a
  probe — and `DOCLING_RS_DML_DEVICE` pins its DXGI adapter, unset = the
  high-performance one) and serve's
  `--idle-unload-secs` / `DOCLING_RS_IDLE_UNLOAD_SECS` (drops the warm
  pipeline, GPU memory included, after N idle seconds),
  `DOCLING_RS_GRAPH_CACHE_DIR` / `DOCLING_RS_NO_GRAPH_CACHE` (ONNX Runtime
  optimized-graph cache, CPU provider only), `DOCLING_RS_OCR_SESSIONS`
  (parallel single-thread OCR lanes; byte-identical output),
  `DOCLING_RS_MAX_MEMORY_MB` + `DOCLING_RS_MEMORY_WATERMARK_PCT` (serve
  admission control), `DOCLING_RS_FP32`,
  `DOCLING_RS_EP` (GPU execution providers), `ORT_DYLIB_PATH` (an
  `ort-load-dynamic` build only, #504: the `libonnxruntime.so` to `dlopen`;
  unset → `.models/onnxruntime/<soname>` then the library search path; missing
  → the ML stages degrade like a missing model; `download_dependencies.sh
  --with-onnxruntime` installs the *supported* runtime, #954: on s390x the
  models-release tarball, elsewhere Microsoft's 1.31.0 archive for the host
  checked against the archive/library/commit pins in the script, the table
  `docs/IBMZ.md` "Runtime provenance & advisories" mirrors — move both with
  `ort-sys`; the s390x library is
  `onnxruntime-linux-s390x.tar.gz` in the models release —
  `onnxruntime-s390x.yml` / `build_onnxruntime_s390x.sh` cross-build it,
  `download_dependencies.sh` fetches it on an s390x host), `DOCLING_RS_ASR_LANG`,
  `DOCLING_RS_OCR_LANG` (en default; `ch` = the docling-conformance OCR
  model, which conformance scripts pin themselves; BCP-47 tags for either
  language — `en-US`, `zh-Hans` — resolve to the same two, #388),
  `DOCLING_RS_OCR_ENGINE` (#460; `ppocr` default | `tesseract` = the system
  binary on the same layout-region crops — `DOCLING_TESSERACT` names it,
  `DOCLING_RS_TESSERACT_PSM` its page segmentation mode,
  `DOCLING_RS_TESSERACT_DPI=0` drops its `--dpi` hint (docling#5564),
  `DOCLING_RS_TESSDATA_DIR` its data; under it `ocr_lang` is tessdata stems /
  BCP-47 tags), `DOCLING_RS_OCR_MODE` (#254; docling's `OcrMode` —
  `full_page`/`layout_regions` force-discard the text layer),
  `DOCLING_RS_OCR_SCALE` (#254; OCR input px/pt — resampled from the 2.0
  render; docling's default is 3; unset, an image input reads at docling's
  effective resolution — 3 px/pt shrunk to RapidOCR's 2000 px longer side,
  #570),
  `DOCLING_RS_OCR_ORIENTATION` (auto default; `off` disables content-based
  un-rotation of raster-rotated scans, #225 — probed on the detector's boxes
  with a confidence margin since #571), `DOCLING_RS_PDF_WORD_GAP` (#921;
  `adaptive` default = docling-parse ≥ 7's line-local threshold, what
  docling runs on and the baselines pin, plus Sperrsatz detection |
  `legacy` = docling-parse ≤ 6's running-mean word gap | a factor of the
  flanking glyphs' mean advance — `pdf_word_gap` on every surface),
  `DOCLING_RS_PDF_KEEP_TYPOGRAPHY` (#921; off — on keeps `„ “ ‚ ‘`, dashes and
  `…` as drawn instead of docling-parse's ASCII folding, `pdf_keep_typography`),
  `DOCLING_RS_PDF_REPORT_REPAIRS` (#934; off — on, a PDF conversion reports
  what the reader repaired to read it, `pdf_report_repairs` /
  `ConversionResult::pdf_repairs`; `docling_pdf::pdf_repairs` is the same
  check without a conversion),
  `DOCLING_RS_FAIL_ON_EMPTY_PAGES` (#1405; off — on, a PDF/image page that
  produced no text is an `empty_page` error, `partial_success`, CLI exit 1;
  `ConversionResult::pages` / `empty_pages()` report the pages either way,
  `fail_on_empty_pages`),
  `DOCLING_RS_PDF_ORDER_SEPARATORS` (#1092; on — docling#4276's
  `use_reading_order_separators`: the page's long thin rules, from the text
  parser's shape record, divide the reading order; `0` turns them off),
  `DOCLING_RS_PDF_ZERO_ADVANCE_RUN` (#1116; off — on, the glyph after a
  zero-advance one starts a line run as in docling-parse ≥ 7, which cuts an
  Arabic word at its tanween: for comparing against docling, not for reading),
  `DOCLING_CHUNK_TOKENIZER`,
  `DOCLING_RS_DEBUG` (re-enables quiet pipeline diagnostics, e.g. the
  int8→fp32 layout-retry notice), `DOCLING_RS_MAX_XML_DEPTH` (512; XML
  element nesting any input/part may reach — roxmltree recurses per level),
  `DOCLING_RS_LATEX_MAX_MACRO_EXPANSIONS` / `_MAX_MACRO_EXPANSION_CHARS`
  (#1297; 50 000 / 2 000 000 — a LaTeX document's custom-macro budget,
  docling#5610; past it the rest stay as written),
  `DOCLING_RS_SHEET_MAX_CELLS` (10M; a sheet's used area before it is read
  from its filled cells, #1591, and those and its tables' positions before it is
  skipped — calamine materializes a dense grid), `DOCLING_RS_MAX_TABLE_CELLS`
  / `DOCLING_RS_MAX_TOTAL_TABLE_CELLS` (#861; 1M per table, 5M per document —
  docling-core 2.103.1's caps; a docling-JSON, DocTags or DocLang table
  declaring more is rejected with the typed `LimitExceeded`,
  `ConversionError::limit()`, before any grid is materialized),
  `DOCLING_RS_MAX_IMAGE_BYTES` / `DOCLING_RS_MAX_IMAGES` /
  `DOCLING_RS_MAX_IMAGE_TOTAL_MB` / `DOCLING_RS_MIN_IMAGE_BYTES` (#646; 32 MiB /
  unlimited / unlimited / 0 — the per-document budget of the image resolvers
  under `image_sources` = `none` default | `embedded` | `local` | `remote`,
  `fetch_images` being `remote`'s alias; `image_hosts` confines `remote`),
  `DOCLING_RS_ZIP_MAX_ENTRIES` / `_MAX_ENTRY_MB` / `_MAX_TOTAL_MB` /
  `_MAX_RATIO` (10000 / 256 / 1024 / 200; what a ZIP input may make the CLI
  or serve inflate, #557 — `ArchiveLimits::from_env`), `DOCLING_RS_MAX_HTML_DEPTH`
  (2000; over-deep HTML is emitted as text from a linear tag scan, never
  parsed), `DOCLING_RS_MAX_RENDER_PIXELS` (15000; per-side cap on a rendered
  PDF-page bitmap — a crafted `MediaBox` otherwise forces a multi-GB
  allocation that pdfium rejects opaquely / the `image` crate panics on;
  parallels the standalone-image `DOCLING_RS_MAX_IMAGE_PIXELS` cap of 30000),
  `DOCLING_RS_PDF_MAX_STREAM_MB` / `_MAX_CONTENT_MB` / `_MAX_PAGE_OPS`
  (512 / 128 / 10 000 000; `docling_pdf::limits` — what one PDF stream, one
  page's content and one page's operators may cost the text parser; every
  stream decode of the crate goes through `BoundedStream::decoded`, never
  lopdf's unbounded `decompressed_content()`; `0` lifts a bound),
  `DOCLING_RS_DJVU_RENDER_PX` (2500; long-side box a scan-only DjVu page is
  rendered into for the OCR fallback, #434 — DjVu decodes in pure Rust via
  `djvu-rs`, no binary), `DOCLING_RS_RENDERER` (#478; `auto` default = the
  pure-Rust renderer for the model inputs; `docling-parse` = docling-parse's
  Blend2D renderer through the `dlopen`ed shim
  `.docling-parse/lib/libdparse_render.so` (`download_dependencies.sh
  --with-docling-parse` fetches it from the models release,
  `scripts/install/build_docling_parse_render.sh` builds it), missing → one
  warning + the Rust renderer — the conformance scripts set it, the baselines
  are its renders; `rust` = the default spelled out; `pdfium` = the library's
  render, docling's pypdfium2 chain, only with the `pdfium` cargo feature.
  `DOCLING_RS_FONT_DIRS`
  adds host font directories for fonts without a program (`.models/fonts`,
  Liberation/DejaVu/URW/Noto system dirs are scanned by default; a font-less
  host — slim container, bare runner — gets them from
  `download_dependencies.sh --with-fonts` or the `fonts-liberation` +
  `fonts-dejavu-core` packages, which the Dockerfiles install);
  `DOCLING_RS_SYSTEM_FONTS=0` (#633) drops the `$HOME`/system dirs from that
  search so the render depends only on `.models/fonts` + `DOCLING_RS_FONT_DIRS`;
  the Dockerfiles set it, pinning the two font packages they install.
  `DOCLING_PARSE_RENDER_LIB` /
  `DOCLING_PARSE_RESOURCES` override the library and `pdf_resources`
  locations. The PDF baselines — `tests/snapshots`, the groundtruth table —
  are docling-parse-rendered, and `tests/data/pdf/groundtruth` mirrors
  upstream's current files, which docling generates with `do_ocr=False`;
  `pdf_groundtruth.sh` runs `--skip-ocr` to match).

## Conformance & fixtures

- **docling is the reference, not the spec.** Correct, useful output comes
  first; Python docling's behavior is the default to follow where it is
  sensible, and the comparison against it is how changes are measured. A
  deliberate divergence — docling is wrong, lossy, or not worth the cost of
  reproducing — is fine when it is documented: say why in the code comment
  and record it in `docs/MIGRATION.md` (or `docs/PDF_CONFORMANCE.md`'s
  deviations) instead of chasing byte parity. A *difference* from docling is
  a signal to look at, not automatically a bug; an unexplained one is.
- `tests/data/<format>/sources/` + `groundtruth/` (+ `groundtruth_dclx/`,
  `-enriched/`): the corpus mirrored from upstream docling, and the
  regression net for the point above — declarative formats are compared
  against it (byte-for-byte where we do match, and that is the usual case),
  the ML pipeline is pinned by deterministic snapshots (`tests/snapshots/`,
  `scripts/conformance/`, see `docs/PDF_CONFORMANCE.md`). Keep the numbers in
  the docs honest when a change moves them, in either direction.
- Output-regression suite: `crates/docling/tests/regression.rs`, expected
  outputs under `crates/docling/tests/data/<format>/expected/`; regenerate
  intentional changes with `DOCLING_RS_REGEN=1`. **A source file lives in one
  place only:** an upstream fixture goes in the root `tests/data/<format>/sources/`
  and is covered by adding its name to `crates/docling/tests/data/<format>/mirror.txt`;
  only fixtures of our own (formats docling lacks, our regression cases) go in
  `crates/docling/tests/data/<format>/sources/`. The harness fails on a copy
  that exists in both.
- When touching serializers, keep the streaming and buffered paths
  byte-identical — `MarkdownStreamer` tests assert exactly that.
- A `docling-core` serializer change reaches the **PDF** baselines too. The
  main CI jobs never run them (both need the models + the docling-parse shim);
  `pdf-conformance.yml` does, on every PR that touches the PDF stack, the
  serializers, the fixtures or the baselines — it fails on snapshot drift and
  uploads the regenerated tree to refresh `tests/snapshots/` from, and it
  fails when any groundtruth file's diff count leaves
  `tests/snapshots/pdf_groundtruth.tsv` in either direction (a ratchet: an
  intended move is recorded with `scripts/conformance/pdf_groundtruth.sh
  --write`, in the same PR). Still re-run `scripts/conformance/pdf_conformance.sh`
  (snapshots) and `pdf_groundtruth.sh --check` locally in the same PR when
  you can, and keep `docs/PDF_CONFORMANCE.md`'s numbers honest (the job
  only warns when its strict count disagrees with the doc's headline). The
  groundtruth `.md` is a serialization of the committed `groundtruth/*.json`,
  so a serializer-only change is refreshed by re-exporting that JSON — no new
  docling run needed.

## Conventions that keep recurring

- Env knobs go through `docling_core::env` — `flag` (truthy: anything except
  empty/`0`/`false`/`no`/`off`), `nonempty`, `parse::<T>` — and quiet
  diagnostics through `docling_core::debug_log!` (gated on `DOCLING_RS_DEBUG`,
  cached). Never hand-roll `std::env::var` dances in crate code.
- Options plumb through **every** surface in one PR: lib builder on
  `DocumentConverter` → CLI flag → serve option (multipart field + JSON body +
  query param) → Python kwarg → Node option struct → Kotlin builder property. Grep `video_frames` or
  `page_range` for the full pattern.
  An option that fixes what a PDF pipeline is *built* with (the model set,
  what its page workers copy at load) is a field of
  `docling::PipelineSwitches`, read off the options by
  `ConvertOptions::pipeline_switches()`: the server and the CLI batch keep
  their own warm pipeline and build it from there (#1565 — the server listed
  the switches itself, lacked `geometric_tables` and `keep_table_regions`,
  and so accepted both and applied neither). The Node binding's `Pipeline`
  still lists them in `warm_pipeline_config`; a new switch needs a line there.
- A page's OCR passes — what is read, in which order, what the lines do to the
  regions — live in `docling_pdf::page_plan::PagePlan` (#1624), which the
  native worker (`Worker::prepare_page`) and docling-wasm both drive with
  their own models. A new pass or trigger is a step of the plan, never code
  around one caller's inference; it must compile and pass its tests with
  `--no-default-features --features ocr-prep` (CI runs them).
- Degradation over failure: a missing optional tool/model (ffmpeg, enrichment
  model) warns and degrades; only "nothing convertible at all" errors.
- A document with an item tree is described twice — the flat `Node` stream
  (Markdown, LaTeX, Typst, text, chunks) and the tree (JSON, HTML, Pandoc,
  DocLang). #1426 makes the tree the one model: a backend builds its tree
  and its nodes are a walk of that tree, `backend/tree_lower.rs` — the
  docling-JSON reader's walk read off the tree (through the tree's JSON, as
  `backend/lower.rs` did at first, a large Markdown file cost 5× its
  conversion), provenance and pages included (`nodes_paged`: the page list
  rides on the flat nodes' `PageInfo` markers, not on the tree).
  The nodes are **owed, not built**: `lower::lower_tree` only records the
  lowering (`DoclingDocument::defer_nodes`), and `doc.nodes()` runs it the
  first time an export reads them — never for JSON / HTML / Pandoc /
  DocLang, which read the tree (a 7 MB page's node list is 33 MB).
  `nodes` is not a field: `nodes()` reads, `nodes_mut()` lowers what is
  owed and makes the list the document's own, `set_nodes` / `take_nodes`
  / `into_nodes` move it. Four rules follow: nothing between the backend
  and the export may touch the nodes of a tree-backed document
  (`tree_parity.rs` asserts every fixture is still owed after
  `convert`; the picture strip and `derive_table_cells` step aside and
  are applied when the nodes are lowered); read the nodes **before**
  taking or dropping `doc.tree` (`vlm.rs`, `slide_media.rs` — a debug
  assertion catches the other order); a backend that defers must know
  up front that the walk reads its tree (`tree_lower::reads`), since its
  flat walk cannot run later; and the lowering runs **after** `convert`
  returned, on whatever thread exports — state the conversion keeps on
  its thread is gone by then, so `defer_nodes` takes it down and
  `NodeStore::lower_now` puts it back (the Markdown formatting fallback,
  `fallback::with_fallback`; anything new the lowering reads the same
  way).
  The writers do not ask for the list either (#1448): the lowering hands
  nodes over in pieces (`tree_lower::stream` — a piece ends only where the
  walk will not come back, never inside a list group or a track), and
  Markdown, text, LaTeX, Typst, the chunkers and the Markdown stream read
  them a run at a time (`DoclingDocument::for_each_node_run`, whose
  `same_block` keeps a list and a picture's follower in one run). A writer
  that looks ahead across nodes in a new way needs that rule taught;
  `tree_parity.rs::an_export_from_owed_nodes_is_the_export_from_the_list`
  holds every writer to the list at one node a piece.
  The **public model is the tree** (#1454): `DoclingDocument::item_tree()`
  is the backend's tree or the tree of the document's own JSON export
  (`tree_parity.rs` holds every model-free fixture to having one whose
  JSON is the export). The node API (`Node`, `nodes()`, `push`,
  `MarkdownStreamer`, …) is `#[doc(hidden)]` — internal, between the tree
  walk and the Markdown-family writers — so a new public item must not
  mention `Node` in its signature or its docs (`cargo doc --no-deps -p
  docling-core -p docling -p docling-pdf`, then grep the pages). A plugin
  backend builds an `ItemTree` (`add_title`, `add_paragraph`, …) and sets
  `doc.tree`; `convert` lowers it (`lower::lower_tree`, `Backend` flavor)
  when the backend left no nodes.
  A document **without** a tree gets one for DocLang (#1448):
  `DoclingDocument::derived_tree` reads the nodes into the tree docling
  would have (`json.rs`'s derive mode, `Builder::every_layer`: all layers,
  Markdown runs as items, rich cells) and `doclang_tree.rs` serializes it —
  docling-core's `export_to_doclang()` of that JSON to the byte. A paged
  document (PDF, image, boxed sheet) derives the tree of its *export*
  JSON instead (no Markdown read out of page text), and `doclang_tree.rs`
  writes its provenance (#1454: location tokens, page breaks per declared
  page, threads for a paragraph / list / table over several boxes,
  footnotes placed by layout) — measure a change there with
  `PAGED_DUMP=<dir> cargo test -p docling --lib paged_json_doclang --
  --ignored` and docling-core's export of the same JSON; the small
  fixtures in `tests/data/doclang/paged/` (built by
  `scripts/conformance/gen_doclang_paged_fixtures.py`) hold it in CI.
  The nodes' writer (`doclang.rs`) keeps a track holding media, page
  breaks or located items without declared pages, form field regions. The *exported* JSON is that
  structure too for the flat formats docling has no backend for
  (`DoclingDocument::item_structure`, set per format by
  `converter.rs::structured_in_json`: `.doc`, RTF, feeds, e-mail, HWP, …) and the
  flat one for CSV / XLSX / the page pipeline, where it is held to
  docling's; `tests/data/doclang_parity.tsv` is the
  ratchet between the two DocLang writers (`DOCLING_RS_REGEN=1`,
  `TREELESS_DUMP=<dir>` to look; hold a change to docling-core's export of
  the dumped JSON *and* to the nodes' words and markup — the first alone
  is hollow where our JSON is the weak part).
  A docling JSON *input* is a tree too (#1448): `tree_json::tree_from_json`
  is the inverse of the JSON export's tree writer, strict — what it reads,
  `write_tree` writes back (`tree_parity.rs` holds that on every JSON file
  of the corpora), and a file it refuses goes to the flat walk in
  `docling_json.rs`. A field `write_tree` learns to write is one the
  reader must learn to read, or every file carrying it falls back.
  `ItemTree::flavor` says what the nodes keep beyond docling's model:
  `Docling` is the reader exactly (Box Note; `tree_parity.rs`'s
  `the_tree_walk_lowers_to_what_the_json_reader_reads` holds the walk to
  the JSON path on every tree-bearing fixture — a reader change is made in
  `docling_json.rs` *and* `tree_lower.rs`), `Markdown` keeps the source's
  markup, `Html` and `Office` (DOCX, ODF) what those backends' flat walks'
  nodes carried (inline groups, furniture as layered nodes, cell blocks,
  caption links, list markers and `dclx`; the HTML flavor also prints a
  list item's blocks in the item, as AsciiDoc needs), `Backend` the
  reader's nodes plus what a JSON round trip does not hand back (a
  track's media, a rich cell's blocks, layered furniture, an item's link).
  Where each backend stands:
  - **tree only** — DOCX, ODF, PPTX, Keynote, Numbers, JATS, AsciiDoc,
    USPTO, LaTeX, XBRL, DocLang, WebVTT, YouTube, calendar, RIS,
    reStructuredText, Org, DocBook, FB2, OPML, BibTeX: the
    backend builds its tree and
    nothing else; the nodes are `lower::lowered` / `lower::lower_tree`
    (`doc.nodes` on entry holds only the `PageInfo` markers — the page
    list). The lowering is total (past 256 levels it writes the rest
    flat), so there is no fallback and no second walk. The XML readers in
    `docx.rs` (styles, numbering, run text, markers) are shared by
    `docx_tree.rs`, `doc.rs`, `odf.rs` and `pptx.rs`. reStructuredText, Org
    and DocBook each parse into `markup.rs`'s blocks and runs, and its one
    builder makes the tree (`ItemTree::item_paragraphs`: a list item's
    paragraphs and code stay blocks of it): a fourth markup reader starts
    there. The generic XML
    reader (`jats::convert_generic`) lowers a tree it does not attach.
  - **one walk, flat walk kept** — Markdown, HTML. Markdown's default
    mode is its tree whatever the document: a raw HTML block is converted
    on its own and its items inserted at its place, marked
    `TreeItem::flavor` = `Html` for the lowering (#1495). Its flat events
    serve `strict` alone — a rendering with no form in the tree. HTML's
    walk (`html.rs`) renders a table cell's text for the tree
    (`parse_table`) and reads HTML that has no tree: a page past the
    depth cap, and a fragment spliced into a treeless document — a feed
    item, an email body, strict Markdown's raw HTML (`convert_html_flat`,
    `append_fragment`). Tests named
    `the_tree_lowers_to_what_the_flat_walk_builds` (`markdown.rs`,
    `html.rs`) hold each to its flat walk.
  `backend/tree_parity.rs` holds the distance between a document's nodes
  and its tree's lowering — zero since every backend takes its nodes from
  its tree; a line is a backend that drifted: every
  tree-bearing fixture's node-reading exports, rendered both ways, with
  the ones that differ listed in
  `crates/docling/tests/data/tree_parity.tsv` — a ratchet both
  ways (`DOCLING_RS_REGEN=1 cargo test -p docling --lib tree_parity`
  records a move). `TREE_PARITY_ONLY=<part of format/file>` narrows a run,
  `TREE_PARITY_DUMP=<dir>` writes what differs, `TREE_PARITY_FLAVOR=…`
  lowers in another flavor. A fixture agreeing is not enough to switch
  (LaTeX agreed on every fixture and failed five unit tests — three
  docling-core rules the walk had not learned): run the backend's unit
  and suite tests. `ItemTree::text_escape` holds a
  backend's convention about its Markdown (a calendar's unescaped angle
  brackets, RIS's escaped stars) — the tree has the text as it is. A
  construct a tree builder learns to build must be one `tree_lower.rs`
  reads; what docling's model has no field for rides on `TreeItem`
  (`language_hint`, `href_source`).
- A link destination (#1629) sits where a reader lands: `TreeItem::anchors` on
  the item, `Table::cell_anchors` for a plain cell; in the nodes a
  `Node::Anchor` ahead of the block, `ListItem::anchors` on a list item — an
  `Anchor` *between* two items makes two lists of one. The JSON export has no
  field for it; only what one of the document's own links asks for is written.
- Node text is Markdown with nothing escaped but `_ & < >`, so a reader of it
  cannot tell the source's own `*`, backtick, `[…](…)` or `~~` from a
  marker. Where the runs are read back — the flat formats in
  `converter.rs::structured_in_json` — the backend stores such a character
  as a **literal mark** (`docling_core::fallback::literal`, on inside
  `with_literals`, which the converter scopes to those formats): call
  `markdown::escape_text` on a run's raw text *before* the markers go
  around it (or `markdown::literal` where the paragraph is escaped later,
  then `escape_baked`, never `escape_text`, on the baked text). Every export
  puts the character back through `fallback::strip` / `render`; a new
  writer that escapes for its own syntax (as LaTeX and Typst do) must map
  the marks first, and a pass that looks at characters (direction, strict
  cleanup) reads the text without them. `tests/suite/literal_text.rs`
  holds it; a new flat backend added to `structured_in_json` needs a case
  there.
- A `str` is indexed by bytes (`&s[a..b]`, `split_at`) only where the offset
  is known to be a character boundary — it came from `find` of an ASCII
  pattern, or the bytes before it were checked to be ASCII. Otherwise
  `s.get(a..b)`, `chars()` or `as_bytes()`: a multi-byte character where the
  parser expected ASCII panicked the conversion five times (#1421, SYLK,
  MHTML ×2, DrawingML). `tests/suite/utf8_mutation.rs` converts every
  model-free fixture again with multi-byte values in place of its attributes,
  headers and tokens and fails on a panic — it runs with the suite (4 rounds);
  `DOCLING_RS_FUZZ_ROUNDS=60 cargo test -p docling --test suite utf8_mutation`
  after touching a parser (`DOCLING_RS_FUZZ_ONLY`, `DOCLING_RS_FUZZ_DUMP` to
  look at a failure; `fuzz.yml` runs 60 weekly). The sites are held too
  (#1441): CI's lint job counts `clippy::string_slice` per file of
  docling-core + docling (`--lib`) against `scripts/ci/string_slice_baseline.tsv`
  in both directions — a new slice fails until it is `.get(a..b)` /
  `as_bytes()` or the baseline is raised with a reason, a removed one until
  the baseline is lowered (`scripts/ci/string_slice_ratchet.py --write`,
  `--toolchain 1.96.0` for CI's clippy).
- `2.x` is a rolling series (#1437): a minor may break Rust source, users pin
  `=2.x.y` (`crates/docling/README.md`, `docs/MIGRATION.md` "Versioning and
  the Rust API"). The public types that grow are `#[non_exhaustive]` —
  `ConvertOptions`, `ConversionResult`, `ConversionError`, `InputFormat`,
  `DoclingDocument`, `Node`, `PdfPage` and the newer status / error types —
  so a new field or variant is not a break; give a new public struct or enum
  that will grow the attribute from the start. Another crate of the
  workspace (the bindings, serve, the CLI, an integration test) therefore
  builds options as `ConvertOptions::with(|o| o.x = …)`, never as a struct
  expression, and matches those enums with a `_` arm.
- An encrypted input raises the typed `docling_core::EncryptionError` on the
  error's `source()` chain (#636: `ConversionError::encrypted[_with_message]`,
  `PdfError::Encrypted`; read with `ConversionError::encryption()`) — never
  a bare `Parse(String)`, which callers would have to match by text.
- Docs: `README.md` is the overview — keep it at 10–12 screens (headline
  tables, one short section per surface with a link out); the detail lives
  in the crate READMEs (`crates/docling` = the library guide: API, output
  formats, chunking, OCR, VLM…; `crates/docling-cli` = CLI, batch, MCP;
  `crates/docling-serve`; the bindings') and `docs/` (`OPTIONS.md`,
  `MODELS.md`, `DEPLOYMENT.md`, `SECURITY.md`, `IBMZ.md`, `MARKITDOWN.md`).
  `docs/MIGRATION.md` holds the parity tables with real conformance numbers,
  every extension, and the deliberate divergences from docling — update it
  with behavior changes; `docs/PDF_CONFORMANCE.md` for pipeline/model
  changes (its numbers), `docs/PERFORMANCE.md` for speed and memory.
- MSRV 1.92 (1.85 for docling-core), edition 2021; CI lints on the 1.96
  toolchain — `cargo fmt` + clippy clean; comments explain *why*
  (docling parity or a deliberate divergence from it, perf tradeoffs),
  matching the existing dense doc-comment
  style.
