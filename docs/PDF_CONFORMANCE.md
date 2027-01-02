# PDF conformance

How close the Rust PDF pipeline gets to docling's **default** Markdown. Two
references, both run the way docling's `tests/test_e2e_conversion.py` runs
(`do_ocr=False`, layout + TableFormer with cell matching, CPU,
`export_to_markdown(compact_tables=True)`):

* **upstream's committed groundtruth** — `tests/data/pdf/groundtruth/*.md`
  mirrors docling's own `tests/data/pdf/groundtruth` (mirrored at docling
  `f93ee6bc`, 2026-11-20 — #1143; docling#4387 regenerated `2203.01017v2`,
  `2206.01062`, `2305.03393v1` and `newspaper-00` since the `a7760ab`
  mirror of 2026-11-11). `scripts/conformance/pdf_groundtruth.sh`
  scores it with no docling install: `--skip-ocr --compact-tables`, the
  model inputs rendered by docling-parse's renderer
  (`DOCLING_RS_RENDERER=docling-parse`, #478) and the conformance model set
  pinned (fp32 layout, the `ch` OCR pair). This is the headline, and what
  CI checks the headline against. One input is the host's: that renderer
  draws a font without a program (the standard 14) with a system font, from
  `/usr/share/fonts`, `/usr/local/share/fonts` or `~/.fonts`, Liberation
  first, and the baselines are renders with Liberation. On a machine that
  has DejaVu alone, `base14_fonts_rot90` reads its Helvetica line as text
  instead of a heading — 100/101 snapshots and 9/21 here, with nothing
  wrong in the tree; `fonts-liberation` (or the family in `~/.fonts`)
  restores both. `scripts/test/local_measure.sh` says so before it scores.
* **live docling** — the latest published release on the same files with
  the same options (`scripts/conformance/setup-docling.sh`, then
  `scripts/conformance/pdf_live_docling.py OUTDIR tests/data/pdf/sources/*.pdf`
  and a `diff` of each stem against `pdf_groundtruth.sh`'s output).
  `scripts/conformance/conformance.sh pdf` is a different measurement: the
  *runtime* defaults (int8 models, OCR on) against docling's defaults.

Both report **strict** (byte-for-byte) and **whitespace-normalized**
matches; *diff* = changed lines against the reference (one changed line
counts as 2). `tests/snapshots/` pins the pipeline's own output
(`scripts/conformance/pdf_conformance.sh`, every PDF fixture,
deterministic). CI (`.github/workflows/pdf-conformance.yml`) runs both on
every PR that touches the PDF stack, the serializers, the fixtures or the
baselines: it fails on snapshot drift, uploads the regenerated tree to
refresh `tests/snapshots/` from, and fails when any groundtruth file's diff
count differs from `tests/snapshots/pdf_groundtruth.tsv` — worse, or better
but not recorded (`pdf_groundtruth.sh --write`), a ratchet, so the score
only moves on purpose. It warns when the strict count no longer matches the
headline below.

## Current state

**10 / 21 strict** against upstream's groundtruth — **250 diff lines**
since #1388 (2026-12-17: `_match_hyperlink` on every text label, not
footnotes only — `elsevier-00` 234 → 126, its journal homepage and ~50
reference entries now linked as docling links them; snapshots 101/101 with
`elsevier-00`'s refreshed). On the docling-parse **7.29.1** plugin
(2026-12-29, #1293) every count stayed: the groundtruth as recorded on all
21 files, the snapshots 101/101 after one LaTeX figure's was refreshed
(`relative_expert_load_multi_1-6`, a heat-map plot whose mis-detected table
TableFormer cuts differently on the new render). The live comparison below
was measured on 7.28.0 and has not been re-run: 7.29's text-layer fixes
(digit order and the zero-width non-joiner in right-to-left text,
`/ToUnicode` repairs, glyphs repainted before a line continues, inherited
`/Rotate` / `/CropBox` / `/Resources`) are not ported yet. Before it 358
(re-measured 2026-12-05 on the docling-parse 7.28 mirror, #1291: docling#5558
regenerated seven files — `2206.01062`, `2305.03393v1`, `redp5110_sampled`
JSON and pages meta, and `newspaper-00`'s Markdown, which lost the stray
`n` / `m` fragments docling-parse 7.28's overprint passes drop — and with
those passes ported every count stayed: `newspaper-00` 24, whose two lines
moved with the groundtruth; snapshots 101/101 exact after `newspaper-00`'s
same two lines. Before it, 358 on the docling-parse 7.27 mirror, #1290: docling#5456
regenerated 28 groundtruth files at docling `4c0a96d` with what live docling
2.151.1 already read, and the counts fell to the live column below —
`multi_page` 32 → exact, `2203.01017v2` 24 → 6, `2206.01062` 24 → 12,
`newspaper-00` 26 → 24, `redp5110_sampled` 28 → 26, `elsevier-00` 236 → 234 —
while `2305.03393v1` exact → 4: the regenerated file cuts the author block
after `Christoph Auer[…] ,` as live docling does, and we keep it whole.
Before it, 422 — re-measured 2026-11-24: #1233's container de-overlap, docling's order —
the form bucket's survivor elected before a container coinciding with a
table is dropped — took `table_misidentified_as_form` 28 → exact, the
other 20 unmoved; before it, 9 / 21 and 450 on 2026-11-21 on the `f93ee6bc` mirror, after the PDF part of the
upstream sync — #1144's docling#4387 hyphens and the docling-parse 7.26/7.27
ports, #1150–#1155 — every file's count as on 2026-11-17; snapshots 101/101
exact). The mirror refresh at
docling `a7760ab` added three fixtures — `acroform_sample` (16),
`elsevier-00` (287), `newspaper-00` (26) — and changed none of the others;
the 18 files scored before went 180 → 168 with docling-parse's outline
boxes for a font whose descriptor metrics it rejects (the parity table:
`2305.03393v1` 8 → exact, `redp5110_sampled` 30 → 26), then to 182 with
docling-parse 7.25's symbol-font decoding (#1113, the parity table:
`2203.01017v2` 12 → 24, `redp5110_sampled` 26 → 28) — a move *toward*
live docling, whose 7.25 reads what the groundtruth, still 7.24, does
not. docling-parse's char box — the font's descent and ascent scaled by
`CapHeight / Ascent`, the parity table — then took the 21 files 511 → 450:
`elsevier-00` 287 → 236 and `table_misidentified_as_form` 38 → 28, the
other 19 unmoved.

Against **live docling 2.156.0** (docling-parse 7.28.0, docling-core
2.109.0, docling-ibm-models 4.0.5, torch 2.15 CPU; measured 2026-12-06)
the score is the groundtruth's: live docling reproduces upstream's
committed groundtruth byte for byte on all 21 files, so the 21 score
**10 / 21 strict, 250 diff lines** against it too, file for file the
left column below. `base14_fonts` and `docling-rs-demotion-repro`, our own
fixtures without a groundtruth, are exact against it as well. With the
*runtime* defaults instead of the pinned conformance set (int8 models, the
SIMD resize) the same 21 files score 476 lines — `table_misidentified_as_form`
exact → 48, `table_mislabeled_as_picture` 24 → 39, `elsevier-00` 234 → 264,
`2203.01017v2` 6 → 13, `2206.01062` 12 → 18, `2305.03393v1` 4 → 10,
`newspaper-00` 24 → 28, `redp5110_sampled` 26 → 28.

Before: live docling 2.151.1 (docling-parse 7.27.0, docling-core 2.107.1,
docling-ibm-models 4.0.4; measured 2026-11-21) scored the 18 upstream
fixtures **6 / 18 strict, 360 diff lines** and differed from upstream's
groundtruth of the time on seven files (96 lines) — docling-parse 7.25's
word segmentation (docling-parse#437) and font decoding (docling-parse#431),
both ported here (#1113), which the groundtruth had not been regenerated
with. docling#5456 and docling#5558 regenerated it (#1290, #1291), and the
two references are one again.

| PDF | vs groundtruth | vs live 2.156.0 | dominant remaining blocker |
|---|---:|---:|---|
| picture_classification | **exact** | **exact** | — |
| 2305.03393v1-pg9 | **exact** | **exact** | — (TableFormer table, cell for cell) |
| amt_handbook_sample | **exact** | **exact** | — |
| code_and_formula | **exact** | **exact** | — |
| right_to_left_03 | **exact** | **exact** | — |
| 2305.03393v1 | 4 | 4 | — (the figure file names' underscores: outline boxes, a cell assigned once); live 2.151.1 and the docling-parse 7.27 groundtruth (#1290) cut the author block after a comma (`… Christoph Auer[…] ,` / `and Peter Staar[…]`), we keep it whole |
| table_misidentified_as_form | **exact** | **exact** | until #1233 (28 / 28) the container de-overlap kept the field form nested in the whole one, and the form's table, pictures and heading fell outside it |
| base14_fonts_rot90 / _rot180 / _rot270 | **exact** | **exact** | — (`/Rotate` display-frame normalization, docling#4008; our fixtures, groundtruth = the unrotated upstream file) |
| right_to_left_01 | 2 | 2 | docling-parse cuts `أيضًا` before its tanween (`أيض ً`); we keep the word. `DOCLING_RS_PDF_ZERO_ADVANCE_RUN=1` cuts it as docling-parse does, and the file is then exact |
| right_to_left_02 | 2 | 2 | one word's place at a line start (`ووف`), the same cut: exact under `DOCLING_RS_PDF_ZERO_ADVANCE_RUN=1` |
| normal_4pages | 8 | 8 | docling folds the page-number glyph into the heading (`## 들어가며 1`), we emit it as its own item; one paragraph docling breaks before its last line |
| 2203.01017v2 | 6 | 6 | line-end hyphens docling fuses (`im-`/`balance`, `appear-`/`ances`; `column- and` is our #920 divergence), `\|T \|`; the groundtruth's glued author names (`KhurramAzeemHashmi`) and its `3`/`7` for the table's check marks (docling-parse 7.24), which live docling reads like us — `Khurram Azeem Hashmi`, `✓`/`✗` (#1113) |
| 2206.01062 | 12 | 12 | `tildelow10%` (docling-parse's glyph-name mapping; we read `~10%`), the author block and one paragraph in another place; the groundtruth's glued words (`RELATEDWORK`, `mAP@`) and live's `mAP @ 0.5` vs our `mAP @0.5` |
| acroform_sample | 16 | 16 | AcroForm widgets: docling's `extract_form_fields` turns the field value (`Ada Lovelace`) and the check boxes (`- [x]` / `- [ ]`) into form items and links the last line; not ported — we read the drawn labels as one paragraph |
| newspaper-00 | 24 | 24 | line-end hyphens docling fuses (`Subventionier-`/`te`); the groundtruth glues words before a capital (`ChefredaktorinDésiréePomper`), live splits them like us — but where live splits a lowercase word from a following `W` (`unseren Werbekunden`, `im Wettbewerb`) we still glue it (docling-parse#437's em-based gap, not ported yet); `Co-Geschäftsleiterin Hug AG` one block there, two here, and a paragraph docling breaks before its last line |
| multi_page | **exact** | **exact** | only the groundtruth's `∞` list bullets (`- ∞ IBM MT/ST …`), docling-parse ≤ 7.25's reading of the MacRoman `SymbolMT` bullet; docling-parse 7.26 (docling-parse#370, #1152) reads `•` and docling drops it as the marker, as we do |
| redp5110_sampled | 26 | 26 | monospace code docling-parse spaces around punctuation (`EMPLOYEES .`, `( SESSION_USER , 'MGR' )`); a list bullet docling-parse reads as its CID (`r`), we as `�`; the groundtruth's private-use arrows (`\uF0AE HR\_SCHEMA`), which live docling reads like us — `→ HR\_SCHEMA→` (#1113) |
| table_mislabeled_as_picture | 24 | 24 | the survey over-detected as tables; blank cells docling keeps |
| elsevier-00 | 126 | 126 | roughly two thirds: soft hyphens — docling keeps a line-final U+00AD and a space (`excep­ tionally`, 57 paragraphs), we join the word; the rest: the two-column body's paragraph order (adjacent `Geological importance` / `Educational potential` paragraphs swapped, affiliations one item off), letter-spaced headings (`A B S T R A C T`, which we join), one table's columns. The hyperlinks (the journal homepage, ~50 reference entries) match since #1388 |

The two Korean pages `skipped_1page` / `skipped_2pages` carry no Markdown
groundtruth and are not scored: docling keeps them out of its end-to-end
tests as fixtures for failed-page handling (`test_failed_pages.py`).

**History.** On the docling-parse ≥ 7.22 groundtruth (#921, upstream
`dc4693f`) the tree went 815 lines (6 / 18) → 389 (7 / 18; the adaptive
word gap, quote folding, RTL pen gaps) → 407 (two #921 divergences:
the clipped word-gap clustering, the 0.35 floor) → 379 (8 / 18; #998's
reading order) → 377 (#1001's cell folds) → 373 (#996, the `bcb3678`
mirror) → 337 (#1003's unmapped glyphs) → 180 through the November
assembly and reading-order ports (docling-ibm-models#185's orphan
fallbacks, lists past asides, #1098's page-break merges, #1092's
docling#4276 separators). Earlier generations: 374 → 328 against the
docling ≥ 2.123 groundtruth (docling-parse ≤ 6), 9 / 17 against the
pypdfium2-era one. The per-change detail is in the git log of this file and
of `crates/docling-pdf/src/assemble.rs`.

## The PDF stack: what the models see, and what renders it

docling ≥ 2.123 converts through `ThreadedDoclingParseDocumentBackend`:
every page image its layout, TableFormer, OCR and enrichment stages consume
comes out of docling-parse's **own renderer** (`blend2d_renderer.h`: glyph
outlines from FreeType, filled by Blend2D's analytic anti-aliasing, embedded
programs first and its bundled fallback faces otherwise, no supersampling).
pdfium — the `PyPdfiumDocumentBackend` chain this pipeline used to reproduce,
1.5× render + PIL-BICUBIC — is a backend docling still ships but no longer
runs by default, and the two renders differ on ~10 % of a text page's pixels
(the anti-aliasing of every glyph edge and hairline, not the content): on a
borderline region heron labels a whole table the other way (#478).

The pipeline is therefore built around docling-parse's frame, and nothing in
the default build is a native PDF library:

| need | answered by |
|---|---|
| page count, geometry, `/Rotate`, link annotations | `pdf_meta.rs` — the lopdf object model, `CropBox ∩ MediaBox` with pdfium's fallbacks, rotation normalized as `CPDF_Page::GetPageRotation` does; checked identical to pdfium on every corpus page (`pdfium_backend::tests::pdf_meta_matches_pdfium_on_the_corpus`, `--features pdfium`) |
| the text layer | `textparse.rs` — the only source since the pdfium text fallback was measured to add nothing on any page of the corpus and removed (the parser and pdfium were empty on exactly the same 38 pages) |
| an image-only page's bitmap (scans) | `raster/` — pdfium's rendering of such a page **byte for byte** (`CStretchEngine`, libjpeg-exact `DCTDecode` incl. the reduced IDCTs, `FaxDecoder`, stencil masks, `LoadPalette`): 22/22 fixture renders and 165/165 synthesized pages identical to `FPDF_RenderPageBitmap`. It decodes `JBIG2Decode` scans (#811, through the renderer's decoder, the packed bitmap pdfium's JBig2 module hands `CPDF_DIB`) and declines (and the page renderer below draws) JPX (decoded there, #598), CMYK/Lab/Separation/DeviceN and non-sRGB ICC images, `/SMask` and colour-key masks, 16-bit samples, non-axis-aligned placements, transparency groups, pages with drawn paths or visible text |
| the model inputs of every other page | `render/` — the pure-Rust page renderer, docling-parse's twin (below); `DOCLING_RS_RENDERER=docling-parse` takes them from docling-parse's renderer itself through the `dlopen`ed shim |
| a file lopdf cannot read; `DOCLING_RS_RENDERER=pdfium` | pdfium, only in a build with the opt-in `pdfium` cargo feature (`docling-pdf`, forwarded by `docling`, `docling-cli`, `docling-serve`); without it the choice warns once and renders in Rust, and an unreadable object model fails with the install hint |

**Encrypted PDFs** open through lopdf: the empty user password most
"protected" files carry is tried silently, the document's password
(`--password`, also docling's `--pdf-password` — the `password` option on
every surface since #611/#625, `PdfMeta::open_with_password`) decrypts at load,
and a missing one is the error docling raises (`pdf: the PDF is encrypted: a
password is required` — the `pdf_password` snapshot records it; a wrong one
says `… and the password is wrong`).

### The renderer (`crates/docling-pdf/src/render/`)

≈9,000 lines reproducing docling-parse's drawing rules in its frame:

* **Canvas and frame** (`render/mod.rs`): `ceil(extent − 1e-6)` pixels per
  side, the crop box stretched onto the whole canvas, drawn unrotated and
  `/Rotate` applied to the finished pixels, premultiplied RGBA over white →
  RGB. A `Renderer` owns one document's caches (parsed fonts, the CMYK table,
  decoded image samples under a 256 MB budget) across the two scales the
  pipeline renders every page at.
* **Content streams** (`render/content.rs`): the graphics state, paths and
  their painting operators, clipping (a rectangle clip is a box
  intersection; any other path a coverage mask over the shape's box, cached
  by path hash), ExtGState alpha / blend modes / line parameters, colour
  operators over DeviceGray/RGB/CMYK, Indexed, Lab, ICCBased (by `/N`),
  Separation / DeviceN (PDF functions of types 0/2/3/4 in
  `render/function.rs`) and Pattern spaces; text objects with every
  `Tf`/`Td`/`TJ`/`Tz`/`Ts`/`Tr` rule; Form XObjects; transparency groups
  and ExtGState soft masks (#1440 — the one place it leaves docling-parse
  on purpose, below);
  shadings of all seven types and tiling patterns; Widget annotation
  appearances (the only annotations docling-parse draws); and the details a
  byte oracle exposed — minimum stroke width one pixel, line width scaled by
  √|det CTM|, dashes drawn, CMYK through docling-parse's Yule–Nielsen
  Neugebauer model (`render/color.rs`; pure K is (35, 31, 32)), an
  unresolvable glyph as its thin blue box.
* **Fonts** (`render/font/`): TrueType/OpenType and bare CFF through
  `skrifa` / `read-fonts` (#952 replaced the unmaintained `ttf-parser`,
  RUSTSEC-2026-0192: 110 of the corpus's 119 pages pixel-identical, the
  rest within 0.013 % of their pixels, the shim-pinned baselines
  untouched), the Type 2 `dotsection` operator stripped first
  (`dotsection.rs`, #531 — it used to abandon the glyph, so FrameMaker
  index pages lost their dot leaders and heron read them as one table),
  a "tricky" TrueType — one FreeType flags `FT_FACE_FLAG_TRICKY` (DFKai-SB,
  MingLiU, PMingLiU, …: glyphs assembled from components only the font's
  bytecode puts in place) — through skrifa's TrueType interpreter at one
  pixel per font unit, the advance the unhinted one, as docling-parse 7.27
  draws it through FreeType (docling-parse#478, #1155; `mod.rs` `Hinted`):
  drawn unhinted its Chinese text came out as scattered strokes. On
  docling-parse's regression page `1530ae26884967ac_0004.pdf` (a Taiwanese
  bank form set in DFKai-SB and PMingLiU) the render's mean absolute error
  against pypdfium2 at scale 2 falls from 11.38 to 4.24 (changed-pixel
  ratio 0.151 → 0.115; docling-parse's own: 10.33 → 4.83); no corpus PDF
  embeds such a font, so every corpus render is unchanged,
  Type 1 through an own charstring interpreter (`type1.rs`),
  Type 3 through the glyph procedures, selected per ISO 32000-1 9.6.6 /
  9.7.4 (`/Differences`, base encodings, `cmap` subtable rules, `post`
  names, predefined and embedded CMaps, `/CIDToGIDMap`); fonts without a
  program draw from a host face (`fallback.rs`: `.models/fonts`, then the
  Liberation / DejaVu / URW / Noto directories, `DOCLING_RS_FONT_DIRS` adds
  more, `DOCLING_RS_SYSTEM_FONTS=0` leaves the host directories out so the
  render is the deployment's alone, #633; a host without fonts draws each glyph's box — `download_dependencies.sh
  --with-fonts` fetches Liberation + DejaVu, the Docker images install the
  same two packages).
* **Images** (`render/image.rs`): the raster's decoders behind a general
  sample reader (1–16 bpc, every colour space above, `/Decode`, `/SMask`,
  stencil and colour-key masks, `/ImageMask` stencils in the fill colour),
  a JPEG decoded no larger than the page needs — docling-parse's
  `codec_reduction_shift` against its `bitmap_target_pixels_per_unit` (1.0,
  docling's `render_scale`), or the render's own scale when that is finer
  (`image::decode_target_ppu`: docling-parse#429, 7.23, decodes the samples
  again for a re-render finer than the decode): a 300 dpi scan is decoded at
  a quarter for the scale-1 layout image and at half for the scale-2 canvas
  the TableFormer and OCR crops come from, through libjpeg's reduced IDCT
  (until 2026-12-02 the scale-2 canvas blitted the quarter *up*, as
  docling-parse ≤ 7.22 did) — then
  reduced by its integer factor `fx = sw / dst_w` with premultiplied box
  averaging before the bilinear blit; a JPEG 2000 image (`JPXDecode`) is
  decoded by `hayro-jpeg2000` (`render/jpx.rs`, #598 — within ±1 of OpenJPEG
  on the NASA scans; the reduction hint becomes its target resolution, the
  codestream's colour space stands in for a missing `/ColorSpace`, its alpha
  channel is the soft mask under `/SMaskInData`), where it used to be a
  mid-gray placeholder that left the layout model a blank rectangle: the
  picture box lost its confidence, ran over the caption below, and two
  stacked photos fused — docling-parse decodes JPX, so the shim run never
  showed it. JBIG2 decodes too since #811 (`hayro-jbig2`, the same
  project's decoder, `/JBIG2Globals` included): a scanned page's text is
  usually a JBIG2 `/ImageMask` stencil over a JPEG background, and without a
  decoder the stencil drew *nothing* — not even the placeholder — so the page
  rendered as its background alone, blank to the layout model and OCR. A
  stencil no decoder can read now draws the mid-gray placeholder like any
  other undecodable image. The one bitmap that does not follow the hint is
  a text-less page's, which goes to OCR: it decodes at full size
  (`Renderer::render_with_hint(…, 0.0)`) so the recognizer reads the scan's
  resolution, not a quarter of it blitted up — the same deliberate deviation
  the pdfium-exact raster of a scan makes under the shim.
* **A content pre-pass** (`render/prepass.rs`) for what lopdf's content
  lexer does not hand over: inline images with abbreviated or filtered
  parameters, and the Type 3 operators `d0`/`d1`.

**Measured against the shim** (`render::tests::against_the_docling_parse_shim`,
run when `.docling-parse/lib` is present — every PDF the snapshot corpus is
generated from, at scales 1.0 and 2.0; `examples/render_compare.rs` for one
page with a diff image): **376 renders, mean |Δ| 0.89 / 255 per channel,
worst 3.28** (`otsl_proof_v3`, a dense LaTeX figure: glyph edges), against
the v7.29.1 shim (2026-12-29; the same two numbers as against v7.28.0 —
20 % of the corpus renders differ between the two plugins, nearly all by
under 8 / 255, and where they differ visibly 7.29 moved toward this
renderer: the hatching of `amt_handbook_sample`'s illustrations, 72.5 →
1.5 on the changed pixels). The shim's move from v7.22.1 to v7.28.0
alone took it to 0.98 / 5.94 — the scale-2 renders of image-heavy pages
(`table_misidentified_as_form`, `elsevier-00`, the scans), docling-parse#429
above — and the port of that re-decode brought it back. Before
the reduced JPEG decode the pdf fixtures alone measured 1.05 / 5.89, the
worst page a scan drawn from its full-size decode. The renderer is *not*
byte-identical to Blend2D — its analytic rasterizer, FreeType's hinting-free
outlines and its JIT compositor round differently from tiny-skia, and
Blend2D's bilinear weights are 8-bit — so the shim stays the reference the
baselines are pinned to and the test gates a regression (worst < 10,
mean < 2), not identity. What that gap does to the models, scored against
the docling-parse-rendered baselines with the two conformance scripts
(2026-11-17; re-measured 2026-12-02 on the v7.28.0 baselines: the same
numbers; the groundtruth column predates the docling-parse 7.27 mirror,
#1290):

| model inputs rendered by | snapshots exact (101) | groundtruth (21 files) |
|---|---|---|
| docling-parse shim (`DOCLING_RS_RENDERER=docling-parse`, the reference) | 101 | 422 diff lines, 10 strict (450, 9 before #1233); 358 on the docling-parse 7.27 mirror (#1290) |
| **Rust renderer** (the default) | 77 | 597 diff lines, 7 strict |

The groundtruth gap is in six files: `2203.01017v2` 24 → 66 and
`redp5110_sampled` 28 → 53 (TableFormer grids), `right_to_left_03`
exact → 28, `table_mislabeled_as_picture` 24 → 40, `elsevier-00` 236 →
270, `2305.03393v1` exact → 6 (Fig. 5's caption box reaches the file
name's underscores, 0.08 pt clear of it under the shim's render).
`table_misidentified_as_form` goes the other way, 28 → 18; the others
move by at most 4 lines.

Heron's borderline labels move with ±1/255 of anti-aliasing, so the
snapshots that drift are the ML-borderline ones: the matplotlib heat-map
figures of `2412.19437`, whose tick-label soup TableFormer reads as
differently shaped grids, `redp5110`'s TOC, `html_v_otsl_intro_v2`,
`2203.01017v2`. What separates the two renders there is the anti-aliasing
of text, not its placement: the ink per glyph is the same and there is no
sub-pixel offset, but tiny-skia puts it on fewer, darker edge pixels (6.6 %
vs 5.5 % of `2206.01062` p2 below mid-gray). Closing the rest means
Blend2D's analytic coverage and 8-bit bilinear weights, FreeType's outline
flattening, and docling-parse's font-similarity resolver with its bundled
faces — each a measurable step on the same test.

Mesh shadings and soft-masked images with a `/Matte` are drawn as
docling-parse 7.29 draws them (#1293): a tensor-product patch (shading type
7) interpolates its corner colours over a 16 × 16 grid, pixel for pixel the
reference on four of six probe pages (mean |Δ| 0.004 filling a path and 0.2
at half opacity, anti-aliasing and rounding), and an image preblended with a
matte gets its own colours back (0.33–0.45, the distance of the same image
without one; 4–17 before). The same rasterizer serves what the reference
does not draw: a Coons patch (type 6) painted by `sh` or with a `/Function`,
and the triangle meshes (types 4 and 5). Where it does draw a type 6
pattern, it fills thousands of separately anti-aliased triangles, whose
edges show as a light net over the shape; here there is none — a deliberate
difference (mean |Δ| 4.0 on the probe, 17.2 when a patch was one flat
colour). A shading's `/BBox` clips it, in a pattern of any type too, where
the reference honours it for type 7 alone. In the corpus one page of the 2
101 has any of this, a logo with a `/Matte` on `right_to_left_03` p1; its
text output did not change.
Annotations are drawn as 7.29 draws them: every appearance that is page
content, a markup annotation's with its own `/XObject` resources included.

Synthetic pages (`render::synthetic`, 37 tests) pin the frame mapping, the
crop box, `/Rotate`, strokes, alpha, clips, images with a stencil or a
matte, shadings, meshes, tiling patterns, form `/Matrix` + `/BBox`, group
alpha, widget flags, fallback-face text, Type 3 procedures, the CMYK model
and cache reuse. Cost in release (scale 2.0): a plain text page 50–60 ms
(the shim 70–80), `2206.01062` p1 with its 10k glyphs and six images 200 ms
(shim 470), the clip-heavy `amt_handbook_sample` p1 190 ms (shim 220);
`DOCLING_RS_TIMING=1` breaks it down (`render.content`, `render.glyph_fill`,
`render.apply_clip`, `render.clip_mask`, `render.sh`, `render.pattern_fill`,
`render.image`, `render.image_decode`).

### Development oracles

* **The docling-parse shim** (`.docling-parse/lib/libdparse_render.so` +
  `pdf_resources/`): docling-parse v7.29.1 (v7.28.0 until 2026-12-29,
  v7.22.1 until 2026-12-02 — docling 2.159 requires `>= 7.28.0` and a fresh
  install resolves 7.29.1) built with one extra target, a C
  ABI over `pdf_decoder<DOCUMENT>` + `renderer<BLEND2D>`
  (`crates/docling-pdf/ffi/docling-parse-render/dparse_render.cpp`,
  reproducing `docling_threaded_renderer::worker_loop`). `download_dependencies.sh
  --with-docling-parse` fetches it from the models release
  (`docling-parse-render.yml` builds it per platform),
  `scripts/install/build_docling_parse_render.sh` builds it locally.
  `scripts/conformance/dparse_render_check.py` compared it with the Python
  package's `PageParseResult.get_image`: 220/220 corpus renders (v7.29.1
  against the 7.29.1 package; 220/220 on v7.28.0, 176/176 on v7.22.1)
  byte-identical, so what the conformance scripts score is exactly docling's
  input. The pipeline loads it only under `DOCLING_RS_RENDERER=docling-parse`,
  which `pdf_conformance.sh` and `pdf_groundtruth.sh` set because the
  baselines are its renders. One deliberate deviation inside that path: a
  page without a text layer keeps the Rust raster's (pdfium's) bitmap for
  OCR — Blend2D's blit of a scan reads `JsON` where pdfium's reads `JSON` —
  while its layout image is docling-parse's.
  And one in the Rust renderer itself (#1440): docling-parse applies no
  ExtGState soft mask and draws a transparency group straight onto the page
  with the group's alpha pushed down onto its contents
  (`enter_transparency_group`), so a page whose design rests on a mask — a
  panel fading out over a photograph, a vignette, a drop shadow — shows the
  layout model a picture no viewer shows. The Rust renderer renders the
  mask (`/Luminosity` and `/Alpha`, the backdrop colour, the transfer
  function; ISO 32000-1 §11.6.5) and composites a group painted under an
  alpha, a blend mode or a soft mask as a unit (§11.6.6; isolated,
  non-knockout). A group painted opaque with `Normal` blending and no mask
  is drawn as before, so only pages that use transparency change: of the
  125 pages of the four corpus files with an ExtGState soft mask (the first
  60 of the two long ones), 17 — 16 of them closer to poppler's render than
  before and one further by 0.08 grey levels, the three that move most from
  a mean difference of 53–103 levels to 3 (`tests/rag/data/ac9aa244….pdf`
  pages 1, 8 and 32: a solid panel covered the whole photograph). The
  buffers are canvas-sized, reused, and bounded (four nested, 256 MB
  alive, 64 canvas areas of off-screen work a page); past that a group is
  flattened and a mask ignored, as before. A group of one object
  composites to the same picture give or take 8-bit rounding — the six
  attention figures of `latex/1706.03762` move by at most 7 grey levels —
  at about three times the render time of such a figure (0.05 s for 0.015).
  `DOCLING_RS_RENDER_TRANSPARENCY=0` restores docling-parse's flattening;
  the baselines, being docling-parse's renders, do not move.
* **pdfium** (`.pdfium/lib/libpdfium.so`, `libpdfium.dylib` on macOS): only a
  build with the `pdfium` feature loads it — for `DOCLING_RS_RENDERER=pdfium`
  (docling's pypdfium2 chain), for a file lopdf cannot read, and for the
  raster / object-model oracle tests (`raster::tests::matches_pdfium_on_the_scanned_fixtures`,
  `synthesized_pages_match_pdfium`, `pdf_meta_matches_pdfium_on_the_corpus`).
  `publish-models.yml` keeps re-hosting it for those tests.

## Layout post-processing and assembly: what is ported, and where

docling's `LayoutPostprocessor`, `ReadingOrderPredictor` and
`PageAssembleModel` are ported rule by rule; each landed as a deterministic
snapshot update and is measured against the groundtruth table above. The
table maps the upstream rule to the code that carries it (the per-fixture
diff history of each port lives in the git log of these files).

| upstream rule | what it does here | where |
|---|---|---|
| per-label confidence thresholds, bucketed overlap resolution (regular / picture / wrapper), `_handle_cross_type_overlaps` (docling#4059: a coincident pair within 0.1 confidence keeps the richer label) | the raw RT-DETR detections are thresholded, then one survivor per overlapping group per bucket; a regular region absorbed by a table / index / picture is dropped so it isn't emitted twice | `layout::label_threshold`, `assemble::resolve`, `handle_cross_type_overlaps`, `drop_contained_regulars` |
| full-page picture filter (upstream since 2.15) | a `picture` covering > 90 % of the page is the page, not a figure: dropped before overlap resolution so a whole-page diagram's labels read out as text (an image input without text is an empty document, as docling's is) | `assemble::drop_full_page_pictures` |
| same-label picture dedup, `_remove_overlapping_clusters(tables, "wrapper")` | a figure detected whole and as sub-panels collapses to the whole box; tables whose boxes overlap (IoU > 0.8 or 80 % containment) keep one survivor (`area_threshold` 2.0, `conf_threshold` 0.2) | `assemble::dedup_pictures`, `remove_overlapping_specials` |
| `_assign_cells_to_clusters`, `_find_unassigned_cells` | exclusive cell assignment: each non-empty cell goes to the single best-overlapping regular region at > 0.2 intersection-over-self; cells no regular claims become orphan text regions; orphans > 80 % inside a picture or table are that special's children (a picture's are nested under it in the JSON — `Node::PictureChildren` — and left out of the reading order, like upstream's `_set_cluster_children`) | `assemble::add_orphan_regions`, `picture_parents` |
| `_adjust_cluster_bboxes`, `keep_empty_clusters=False`, the three merge rounds (#419) | once cells are final, every regular region is fitted to its cells' union, an empty regular region is dropped, and orphans inside a fitted box fold in — before TableFormer and the reading order, which never see the raw model boxes. Only into a region whose *raw* box the orphan touches: `_remove_overlapping_clusters` finds partners in `regular_index`, an R-tree built once from the raw clusters and never updated, so an orphan a fitted box grew over but its model box did not reach stays an item of its own, and keeps its cell — a cell is assigned once in docling, so on a tie the orphan beats the grown box (2305.03393's Fig. 5 file-name underscores, `\_` items before the caption) | `assemble::fit_regions_to_cells`, `assign_cells` |
| OCR'd pages: `_should_prefer_cluster` / `_select_best_cluster_from_group` (union-find over IoU > 0.8 or 80 % containment) | region-scoped OCR recognizes each region's crop, so a paragraph box over its own line boxes would read the ink twice: such groups collapse to one survivor on the group's union box | `assemble::merge_overlapping_regulars` |
| RapidOCR's crops: the recognizer reads the detector's boxes (#570), warped out of the detector's rotated rectangle (#981) | inside each text/table region the DB detector's boxes (center in the region, taken whole) are the recognizer's line crops — each the quad warped upright (`get_rotate_crop_image`: bicubic, replicated borders; tall crops turned 90°), not its axis-aligned bounding box, which on a scan skewed by 0.6° is a third taller than a 700 px line of 12 px print and squeezed and slanted it into `Baccalaatpoesne accurlatci usgers` (7 of 32 lines on the reporter's scan; 0 in RapidOCR with the identical models); a region the detector saw nothing in, or every region without the model, is split into ink-projection strips (the pre-#570 line source, `DOCLING_RS_OCR_LINES=projection`); RapidOCR's `text_score` (0.5) drops low-confidence lines. FUNSD word recall 0.57 → 0.86 on 30 forms, 0.61 → 0.90 on all 199 (Python docling 2.133: 0.85) with the PP-OCRv6 recognizer (`.models/ocr_rec_v6.onnx`, preferred when present) | `ocr_prep::prep_region_lines_det`, `prep_table_words_det`, `ocr_prep::text_score`, `ocr::resolve_rec_pair` |
| `_sort_cells` (docling-parse index order), `PageAssembleModel.sanitize_text` (docling#4052) | a region's cells serialize in source order; lines join with a space except after an *attached* dash, which fuses the wrapped word; a detached dash is kept, and so is an attached one after a one-character token or before a digit (docling#4387: `n-ft`, `pages 65-72`, `682-5540`), still with no space — in the paragraph merge too (`hyphen_belongs_to_word`) | `assemble::cells_text`, `assemble::merge_continuations` |
| `predict_merges` (docling#3888) | cross-column (per page) / cross-page paragraph continuations, never two paragraphs down one column of a laid-out page; a chain that crossed a page break goes on down the new page, as upstream tests the head's page (a hard hyphen before a lowercase continuation joins without it; the head test accepts a trailing comma; tables are in the skip set). Each candidate is tested against the chain's *tail* (docling#5509, docling ≥ 2.155): a continuation at the top of the next column no longer pulls in the paragraphs stacked below it, and the words of a diagram (ModalNet, the 2305.03393 / 2310.06825 figures, the 2206.01062 scan's author block) stay separate items instead of one run-on paragraph. The text-layer paths, one region per line, join wrapped lines down the column under the same tests but keep the head comparison — under the tail rule every such paragraph stopped after its first continued line | `reading_order::predict_merges`, `assemble::merge_continuations` |
| `_init_l2r_map` / `_init_ud_map` (docling#4093, 2.124) | two elements consecutive in assembly order, left strictly of right on one row (vertical IoU > 0.8), are linked left→right and a row is read through before the paragraph below it; the assembly rank is the region's first source cell (a table's or picture's first *interior* cell) | `reading_order::init_l2r` / `init_ud`, `assemble::cluster_cids` |
| `_do_horizontal_dilation` overlap test (docling#5131), `_find_heads` + `_is_separated_above` (docling#4438) — #998 | a narrow box is widened toward its up/down neighbour only if the widened box overlaps no other element (upstream's check ran after the box was written, so it never fired; the port had none), so a box widened over the neighbouring column no longer parents its elements; heads separated by an element strictly between them that spans both horizontally read top-down (centred headings over full-width legal text, OJ L 2025/492), side-by-side columns keep the geometric order. Children still sort by the plain `__lt__`. docling#4276's separators and one-to-one edge test: see the separators row below (#1092). | `reading_order::dilate`, `is_separated_above` |
| `_init_ud_maps`' link between consecutive text that overlaps slightly (docling#4276) | two elements consecutive in assembly order (`cid`, `cid + 1`), neither a table, picture or code, whose left edges agree within 1 % of the page width and where the lower one's top reaches at most 0.25 % of the page height into the upper one, are linked upper → lower: the strictly-above test draws no edge between boxes that touch, so the upper one flowed into whatever it reached next — often the other column — and the column read its paragraphs pairwise swapped. #4276's separators and its other two rules came later (#1092, the row below). | `reading_order::init_ud`, `assemble::order_regions` |
| docling#4276's reading-order separators (`build_page_separators`, `use_reading_order_separators`, on by default) — #1092 | the page's long thin rules divide the reading order. The geometry is docling-parse's — `get_shape_lines` (stroked axis-aligned segments, cut to the clip paths' boxes) and `get_connected_shape_bounding_boxes` (each visible painted path's box, the stroke's half width included, clipped, merged greedily) — recorded by the text parser's own path walk, not the renderer plugin, so every build has it: `re` = `m` + three `l` + `h`, `s`/`f`/`b` close, specks dropped, the line width scaled by the CTM, `CA`/`ca`/`LW` from the ExtGState, a fill in an unresolved Pattern space not painted, a pending `W` captured after the painting operator. Candidates thinner than 3.5 pt (strokes: axis-aligned), merged within 1 pt until stable, kept when 8 % of the width / 5 % of the height long, crossing no text or graphic, not inside a graphic, with content on both sides; none past 5000 candidates (docling#4632). Horizontal separators are nodes of the body's up/down graph — a band a rule closes is finished first (a manual's rows of icon + text read icon, text, icon, text) — and a synchronization point for the interruption test; vertical ones block a same-row link and clamp the dilation; headers, footers and a form's children are ordered without them. With them come #4276's other two rules — a same-row link needs an empty gap (`_has_page_element_between`), the dilation widens only along a one-to-one vertical edge — and two fixes to the port: `_sort_ud_maps` sorts the up map as well as the down map (the upward walk takes the first unvisited parent), and the upward walk stops on a cycle. `DOCLING_RS_PDF_ORDER_SEPARATORS=0` turns the separators off. Not ported: upstream's per-document time budget (the candidate cap bounds the merge; above 10 000 painted paths a page's boxes are not merged and its strokes alone count). | `textparse::record_shape`, `reading_order::build_separators`, `assemble::page_separators` |
| `_readingorder_elements_to_docling_doc`'s `current_list` | only a text element that is not a list item (a heading, a paragraph, a formula, a caption, a page header or footer) closes a list: a picture, chart, table or code block between two list items goes after the list, and the items after it stay in the same list (an icon beside a procedure's step reads after the procedure, which stays one list). In a form or key-value area any other element closes the list, as upstream's `split_lists_on_non_list`. Three cases still differ. Per page: a list running on from the previous page with no page header or footer between does not hold back the new page's first pictures. A form or key-value container inside a list does not close it upstream; here its children are flattened into the page, and the first of them closes it. A table's or picture's footnote is a node of its own here and closes the list; upstream it hangs on its graphic. | `assemble::continue_lists_past_asides` |
| `normalize_extracted_text` (docling#3929, docling#5069) — #1001 | body text and TableFormer cells get the same character folds: typographic quotes / `•` / `⁄` (cells honour `pdf_keep_typography` like body text), Latin ligatures (`ﬅ` is `ſt` → `st`, Dutch `Ĳ`/`ĳ`), the spurious U+F0A0 glyph dropped, and a per-run NFKC of Arabic Presentation Forms-A/B (`ﻣﺎﺮﺱ` → `مارس`) that leaves `x²`, `H₂O` and full-width forms alone. Before, cells only joined `@ ` and kept `it’s`, `“quoted”`, `• dot`. | `assemble::fold_presentation_forms`, `normalize_grid`, `textparse::decompose_ligatures` |
| `_find_to_captions` — `_rank_caption_candidates` + `_match_caption` (#265, #813) | a `caption` reaches the graphics (`picture`, `table` / `document_index`, `code`) in the unbroken run on either side of it in reading order — above *and* below, never across intervening text or the gutter — ranked by the shortest box gap (ties to the preceding graphic), and the graphics are matched by augmenting paths, a caption with a second choice yielding to one with none; #813 was the picture arm only looking *below* its figure, so a `Figure N:` label printed above never bound. Caption text is markdown-escaped on every arm | `assemble::pair_graphic_captions` |
| `DocItemLabel.DOCUMENT_INDEX` on the `TableItem`; an unmatched `CAPTION` cluster as a body `caption` item (#1091) | a TOC region keeps `"label": "document_index"` on its JSON table (and through a JSON read-back); a caption no graphic claims is a body-level `caption` text item, not `text`, and like docling it is no candidate for the sub/superscript stage. The Markdown is unchanged either way; the DocLang export writes it as a located `<text>`, as docling-core does — the 0.9 schema has no top-level `<caption>` (#1103) | `assemble::assemble_page`, `Table::document_index` |
| a formula cluster without formula enrichment (#1120) | docling's `formula` item either way: `orig` the raw glyph text, `prov` the page and box (charspan `orig`'s length, decoded or not), `text` the LaTeX under `do_formula_enrichment` and empty without it. `<!-- formula-not-decoded -->` is the Markdown serializer's spelling of that empty text (and the chunker's); HTML writes `Formula not decoded`, DocLang an empty located `<formula>`. Emitted as a bare placeholder paragraph the formula was a `text` item with no `prov` and no raw text. A formula item read from docling JSON keeps the same shape | `assemble::assemble_page`, `markdown.rs`, `json::add_formula_item`, `backend/docling_json.rs` |
| a table cluster without cells (#1114) | docling keeps every table cluster as a `TableItem`, cells or not: a table pasted as an image on a page converted without OCR is an empty table — no rows, since TableFormer's structure yields a cell only where a word matched — in its place, with its box and the caption the matcher gave it. The emit loop skipped a table region that claimed no text, after `pair_graphic_captions` had consumed the caption's own slot, so the caption — text-layer text — vanished from every export. The JSON is docling's (`num_rows` / `num_cols` 0, `captions` → the caption item, a child of the table), the Markdown the caption line, HTML and DocLang a `<table>` holding the caption; the Pandoc export, which cannot write a column-less `Table`, prints the caption as a paragraph. A grid TableFormer predicted over the pixels with every cell blank is not printed | `assemble::assemble_page`, `pandoc::table` |
| `form` / `key_value_region` containers (docling#4064) | everything > 80 % inside is a child (page headers and footers never), ordered among itself and written where the container sits as its `form_area` / `key_value_area` group (#1233; an empty container an empty group). The bucket is de-overlapped first and a container coinciding with a table dropped after, in docling's order — on the corpus every group and its children match live docling with the fp32 layout model | `assemble::order_with_containers`, `assemble::close_container_group`, `assemble::resolve` |
| a picture ≥ 80 % inside a TableFormer table (docling#3906) | nested in the cell covering it: the cell reads `text  <!-- image -->`, the JSON grid keeps the text | `assemble::match_table_pictures` |
| `ListItemMarkerProcessor` | a leading `-` / bullet / `N.` / `a)` marker is split off the item text; a compound `3.a.` rides in the text (Markdown); the JSON has `orig` with the marker, `text` without, `marker` and `enumerated` as docling writes them (#1111) | `docling-core` list-item processing |
| `_match_hyperlink` | the URI whose annotation rects cover ≥ 0.5 of the region, accumulated per URI, on every text element (#1388; footnotes only before, after an older groundtruth generation). A linked paragraph or footnote is a `Node::LabeledText` (`text` / `footnote` label, JSON `hyperlink` beside the raw text, Markdown `[text](uri)`), a list item carries `href` (JSON `hyperlink`, Markdown `- [text](uri)`), a caption its `href`, a section header or title is a `Node::LabeledText` with a heading `level` (#1397: `## [text](uri)`, JSON `section_header` with `hyperlink` and `level`). Not yet: page headers/footers (furniture, JSON only). A footnote is a merge skip-label, so a paragraph continuing across one is merged past it; a linked paragraph is not merged across a page break | `assemble` (`region_hyperlink`) |
| forced OCR (docling#4061) | `--force-full-page-ocr` / `ocr_mode=full_page\|layout_regions` skip the text-layer decode outright | `pdfium_backend::for_each_page(extract_text = false)` |
| RapidOCR's text detection (#429) | the `PP-OCRv6_det_small` DB detector runs over a bitmap page alongside layout (or ahead of the orientation probe, which reuses its boxes, #571) and adds the lines no recognized cell covers (> 30 % overlap = covered, cumulatively) as orphan cells (confidence 1.0); boxes are ordered by RapidOCR's exact `sorted_boxes` (top edge, then adjacent swaps within 10 px — the first port chained rows transitively and scrambled a two-column newspaper's lines once the boxes became the crops, #570); input capped at RapidOCR's `max_side_len`, 2000 px (`DOCLING_RS_OCR_DET_MAX_SIDE`; 960 was the pre-#570 budget, ~⅓ the time, −0.02 FUNSD recall), and on a scanned PDF page render budgeted under it to the page's own text size (#945, `ocr_det::scan_budget`: the 25th-percentile projection line height kept at 20 px, never under 960 — the scanned PDF fixtures read byte-identically, a 72-dpi form's small print keeps the cap; standalone images, read at 3 px/pt, stay at the cap, their output moves under any input change; `DOCLING_RS_OCR_DET_BUDGET=full` = always the cap); on a page with a text layer the text-less regions (#931) are detected on their own crops at render resolution (a line two overlapping padded crops both found is kept once, the copy its crop did not cut, #1133) and the orientation probe (#936) at the 960 px cap, and the page workers share one detector session, so its ~250 MB activation arena is held once per process, not per worker (#945); without the model OCR stays region-scoped on projection strips | `ocr_det.rs`, `Worker::detect_alongside` |
| `OcrOptions.scale` = 3 + RapidOCR's `max_side_len` = 2000 on image inputs | a standalone image (its own scale-1.0 page) is read by OCR at 3 px/pt shrunk to a 2000 px longer side — docling's effective resolution (#570; a 754 × 1000 form at 2.0); rendered PDF pages keep the 2.0 px/pt render the baselines are pinned to (docling would read them at 2.52 on Letter — a deliberate divergence, kept for the baselines; `--ocr-scale` overrides either) | `page_ocr_scale` |
| pdfium's `CPDF_Page` frame, docling#4008 | glyphs, link rects and the page size live in the `CropBox ∩ MediaBox` frame with `/Rotate` applied to the display frame, so a trimmed book page or a rotated digital page lines its cells up with the render | `textparse::page_box`, `pdfium_backend::to_display_frame` |
| docling-parse's page-box filter (#529) | a glyph is kept only when its whole char box (advance × the font's ascent / descent) lies inside the display box — the CropBox, else the MediaBox — edges included: a FrameMaker print slug beside the CropBox or a tiled page's neighbouring text beyond the MediaBox never becomes a cell (it used to be clamped onto the page edge, often to zero width), and a line crossing the edge is cut at the last glyph that fits, as docling-parse cuts it; no corpus page changes | `textparse::on_page` |
| TeX math-font glyph names, and a `/ToUnicode` value that says nothing (#1121) | docling-parse reads a glyph name through its glyph lists; the names Computer Modern, Latin Modern and the AMS fonts use are not Adobe Glyph List names, and with no ToUnicode a code below 0x20 read U+FFFD (`rt�A(M)�`: `parenleftbig` / `parenrightbig` at codes 0 and 1) and one above it the Latin letter at its code (`Z` for `integraldisplay`, `0` for `prime`, `I` for MSAM's `trianglerightsld`). They resolve by rule — a delimiter in any of its four sizes (`big` … `Bigg`) and a big operator in `text` or `display` size read as the base character — plus a short list (the extensible pieces, CMSY / CMMI / AMS symbols, the spacing accents and marks the Latin table lacked) and the Symbol font's Glyph List names (`universal`, `existential`, `arrowup`). For a code `/Differences` names, a `/ToUnicode` value that is empty or a single NUL, U+FFFD or noncharacter yields to the name (`has_to_unicode`): a figure embedded in 1503.04203 maps its re-encoded glyphs to `<0000>` (`Q = � 12` for `Q = − 1/2`). A name that merely starts with `uni` (`union`) is no longer taken for a `uniXXXX`. Deliberate divergences: `⟨` / `⟩` are the mathematical brackets where docling-parse's lists give the CJK ones, `Delta` the Greek letter where they give the `∆` increment sign. Every other name falls through to the Adobe Glyph List in full (4,282 names — the `afii` Cyrillic, Hebrew and Arabic names, the remaining symbols), compiled in by docling-pdf's `glyph-list` feature and left out of the wasm build; its legacy private-use delimiter pieces read as Unicode 3.2's, its other private-use and control values as unmapped, and its BSD-3-Clause notice ships with every binary as `LICENSE-adobe-glyph-list.txt`. Not taken: lcdf-typetools' `texglyphlist`, which states no license. The three papers of the two issues: 81 line cells with U+FFFD → 0; the corpus snapshots and groundtruth unchanged | `glyph_names.rs`, `adobe_glyph_list.rs`, `textparse::glyph_name_to_char`, `reconcile_stale_tounicode` |
| docling-parse 7.25's font decoding (docling-parse#431) — #1113 | four of its rules. A Symbol / ZapfDingbats `/ToUnicode` into the private-use symbol charset (one code point in `U+F020..=U+F0FF` the face encodes) reads through the face's encoding (`fold_symbol_font_private_use`: redp5110's `U+F0AE` is `→`, a Word bullet `U+F0B7` is `•`); the face is docling-parse's base-font match, the descriptor's font name, then `/BaseFont`, by the face name it contains (`SymbolMT`, `OpenSymbol`; Wingdings keeps its codes). A symbolic simple font that declares no base encoding reads through its embedded program's builtin encoding — after `/Differences` and `/ToUnicode`, before every Latin table (`uses_builtin_encoding`, `builtin_font_encoding`: a Type 1's encoding vector, a CFF's encoding, a TrueType's (3,0) table at `0xF000 + code`; the glyph by its PostScript name, else its TrueType Unicode code point, else, blank, a space): 2203.01017's `Dingbats` `3` / `7` are `/a19` / `/a23`, `✓` / `✗`. A Symbol / ZapfDingbats font that names no encoding reads through the face's own (a non-embedded ZapfDingbats' `l` is `●`), with the face's AFM advances when it ships no `/Widths`. Skia's hexadecimal index names (`/g15C`) are unmapped. The glyph tables are docling-parse's (the Glyph List, `zapfdingbats.txt`, the legacy delimiter pieces rewritten to Unicode 3.2's: `bracerighttp` is `⎫`). Not ported: a symbolic code no table resolves as a glyph marker. docling-parse ≤ 7.25 also read a *declared* encoding through the face (the FontSpecific scheme — `multi_page`'s `∞`); 7.26 narrowed that, the next row. Against live docling 2.150, 489 → 475 lines; only `2203.01017v2` and `redp5110_sampled` move | `symbol_fonts.rs`, `textparse::parse_font` / `decode_code` / `builtin_glyph_text`, `LoadedFont::builtin_encoding_text` |
| docling-parse 7.26's declared encodings (docling-parse#370) — #1152 | a Symbol / ZapfDingbats font that declares a Latin base encoding reads a code through it only where the face has the glyph the encoding names there, elsewhere through the face's own (`get_correct_character`'s `has_glyph_name` test): Symbol + WinAnsi `a×b` is `α×β`, MacRoman `ab` is `αβ`, `multi_page`'s MacRoman `SymbolMT` bullet `•` (docling-parse ≤ 7.25: `∞`); the renderer draws the same glyphs. StandardEncoding and MacExpertEncoding have their own tables, and StandardEncoding is the implied base of a nonsymbolic Type 1 with no `/Encoding` (codes `x ' \` \xae \xaf \xe1 \xf1 \xa4 \xd0 y` read pdfium's `x’‘ﬁﬂÆæ⁄—y`, docling-parse's `x''fiflÆæ⁄-y` after the folding; WinAnsi gave `x'`®¯áñ¤Ðy`); a TrueType without an encoding keeps WinAnsi. Not ported: the curated FontSpecific map of a *symbolic* non-Symbol face with a declared encoding (a LucidaConsole with MacRoman reads `ƒ/·` here, `ÄÚá` there) | `encodings.rs` (now outside the `render` feature), `textparse::simple_encoding_table` / `implied_standard_encoding`, `LoadedFont::load` |
| docling-parse's annotation appearances (`decode_annot_appearance`, in the reference since 7.28) — #1293 | the text of an annotation's normal appearance (`/AP /N`, the state `/AS` names) is page text, read as a form fitted onto the annotation's `/Rect` (ISO 32000-1, 12.5.5): a `/FreeText` note, a stamp, a highlight. Not read: a `/Popup`, a `/Link`, an annotation flagged Hidden or NoView — docling-parse's `annot_is_rendered` — and a `/Widget`, whose appearance is a form field's value: docling-parse reads it as a cell marked `widget` for docling's `extract_form_fields`, which is not ported (the `acroform_sample` row above). The renderer draws the same set, widgets included. Before, a note a reviewer typed over the page was neither read nor shown to the layout model. |
| docling-parse 7.28's overprinted runs (docling-parse#490, replacing 7.26's duplicate cells, docling-parse#367) — #1151, #1291 | `do_remove_duplicate_cells`, on by default. Before the contraction, `remove_overprinted_runs` reads the char cells into provisional lines — a glyph a new show paints again over the previous one starts a line of its own (`restarts_at_same_glyph`) — and drops a line as a copy of a longer one kept before it only with evidence: a whole line with the same text whose glyphs repeat the kept one's one for one within `min(0.5, ½ advance)`, painted again (a stroke + fill pair, or a clip hiding a band across the line), exactly at its place, or right after it in the stream; a shorter fragment only when its glyphs match the kept line's in order *and* the paint explains it. Then `remove_embedded_overprints` reads the copies inside lines: a whole show repeated under one translation (0.07 pt slack), a stroke over a fill, a glyph exactly on another (same show, both lone, or neighbours on a line), the same show stepping back over a glyph (`[(A) 650 (ABC)] TJ` reads `ABC`), a right-to-left chain across a show boundary, faux bold at the four corners of a small square (offsets ≥ 0.08 pt). Candidates come from 0.5 pt grid buckets, eight per bucket at most, so dense overprinting stays linear. After the contraction, `remove_overlapping_text_cells(…, 0.5)` over the word and line cells: same text, font and direction, every corner closer than `min(0.5, 0.1 × the smallest width or height)`, first copy kept. redp5110 p. 10 reads `ENFORCED FOR ALL ACCESS` and `Specifies that the row permission is to be initially disabled` once (7.26's rule: `NFORCED FOR ALL ACCESS`, `S ifi th t th …`, `… initially sabled` beside them), p. 11 `Proc1:` (`P 1` + `roc :`), `ALPHA` with `PHI` over its `PH` keeps both (`ALPHAI`), `PAT` over `BAT` keeps both words. docling-parse#499 (after 7.28: a run of glyphs a show paints again before the line goes on, `(Exercise 32` + `32) was proposed`) is ported too, as before. Not compared: the marked-content id (7.28 keeps a coincident tagged copy as a char cell but out of the words and lines — we drop it, the same text), the widget and artifact state. `shift1pt` (a line again 1 pt right) stays the shadow divergence, MIGRATION §4 item 25 | `dp_lines::remove_overprinted_runs` / `remove_embedded_overprints` / `overlapping_copies`, `Glyph::show` / `render`, `textparse::drop_shadow_runs` |
| docling-parse 7.26's clip boundary (docling-parse#443) — #1150 | every glyph carries the clip in force (`Glyph::clip`: the intersection of each `W` / `W*` capture's box, `q` / `Q` saved, an empty intersection a zero-size box — `clip_bbox`), and a line run breaks between two glyphs fitted into different boxes (`clip_boundary`): both clipped, the clips differ (an edge > 1e-3 apart) and one glyph is cut by its own; one clipped, it is cut and the same box cuts the other. *Cut* = more than 0.2 of the glyph's extent along the writing axis (or of its nominal height, whichever is larger) outside the box; a box shorter than the nominal height never cuts (ink-tight punctuation clips, sliver repaints). A table whose cells clip their text reads `AB-1001-XYZ` / `Replacement of …` (`AB-1001-XYZReplacement …` before); runs under clips that cut nothing still join (`Hello World`), and a clip on the overflowing glyph alone keeps the word (`Montclair`). Words and lines keep the box all their glyphs share, and the duplicate pass (#1151) keeps a token drawn again under another clip. docling itself does not read `clip_bbox` yet: only the grouping reaches its output | `textparse::capture_clip` / `stamp_clip`, `dp_lines::clip_boundary` / `cut_by` |
| docling-parse's char box (`pdf_state<TEXT>`: `compute_rect(font_descent*ratio, font_ascent*ratio, width)`) | a glyph is boxed between the font's descent and ascent **scaled by `CapHeight / Ascent`** (the ratio taken in 0.05..=1; a descriptor without a `/CapHeight` keeps its metrics), so the box tops out at the capitals. A few percent of a line for most faces (a Libertine line cell: 15.3 pt, 16.0 unscaled); for Cambria's regular face — `/Ascent 3117 /Descent -2464 /CapHeight 667` — 1.19 em instead of 5.6 em, without which no line cell is more than a fifth inside its own layout region and the page's lines go to the wrong ones. The line cells of that page match docling-parse's to 0.1 pt and its Markdown docling's byte for byte. On the corpus: groundtruth 511 → 450 (`elsevier-00` −51, `table_misidentified_as_form` −10), and 17 snapshots moved — scored against docling 2.150's own output for those files, 1,023 → 653 diff lines: 11 closer (five now byte-identical, among them a figure title docling reads `nput-Input Layer5`, its first glyph's box crossing the page edge), 4 as far, 2 a little further (`llncsdoc` 38 → 42, the `equations` figure 4 → 6) | `textparse::font_ascent_descent` |
| docling-parse's invalid font metrics (`init_ascent_and_descent`, `needs_embedded_glyph_bbox`) | a descriptor whose `/Ascent` / `/Descent` do not straddle the baseline (`/Ascent 0 /Descent 0`, a math font's two positive values) gives way to a valid `/FontBBox`, an implausible one (beyond ±8000) to its `/FontBBox` edge, and the font's glyphs are boxed vertically by their embedded outline's control box (FreeType's `FT_Outline_Get_CBox`, through the renderer's font loader; the advance stays the width): an underscore is a 0.4 pt sliver under the baseline, its own line cell, and the words around it are not joined across it (`PMC5406406 \_ 003 \_ 01.png`). Without the renderer (the wasm text layer) the font keeps the `/FontBBox` box. `2305.03393v1` exact, `redp5110_sampled` −4 (a heading in docling's place) | `textparse::font_ascent_descent`, `Font::ink_y`, `LoadedFont::glyph_ink_y` |
| docling-parse's char rect (`page_cell.h`, #528) | a glyph drawn with a non-upright text matrix — the `0 s -s 0 tx ty Tm` runs landscape `/Rotate 90` pages are built from, 180°/270°, or tilted — keeps its rotated quad, so the corner-distance contraction reads the line in its own reading order and the cell box is the quad's extent (before: zero-width boxes, every such run dropped; 180° read backwards). Upright glyphs keep the plain loose rectangle, so upright output is byte-identical. redp5110's 90° column headers (`*JOBCTL`, `QIBM_DB_SECADM`, …) now reach TableFormer and the table matches the groundtruth cell for cell (180 → 152 diff lines); the ODF-exported presentations — landscape slides drawn onto a portrait page through a 90° `cm` — get their text layer instead of OCR | `textparse::show_text`, `dp_lines::build_cells` |
| docling-parse `create_word_cells`, the TeX math encodings, the quote-normalization table | word cells are docling-parse's second contraction over the char cells (space glyphs as barriers, erased after); `CMSY*`/`CMMI*` without an `/Encoding` decode by the TeXbook tables; every curly quote → `'` | `dp_lines.rs`, `textparse.rs` |
| docling-parse's `/ActualText` (7.9, `apply_actual_text`, docling-parse#300) | a marked-content span's `/ActualText` replaces the glyphs drawn inside it, by docling-parse's rules: as many characters as cells one for one, any other count the whole text on the first cell over the union of the span's boxes; an empty text removes the glyphs, a span over graphics only or with a text longer than 8 characters and 4 per cell (`/Alt` in the wrong key) is left alone, a named property list is not resolved, the outer of nested spans wins. Before, the glyphs read through the font: a zero-advance caron at a Latin code as `OresMi` (docling#3783), the Arabic marks of a LibreOffice subset whose `/ToUnicode` skips them as WinAnsi digits and brackets (`منع8ا` for `منعًا`). | `textparse::apply_actual_text` |

**Deliberate deviations** (completeness over the metric; each costs a few
diff lines and recovers content docling drops):

* **Rows of an OCR'd list without rules**: where the layout model finds no
  table, every cell is a text of its own, and the same-row rule of the reading
  order (vertical IoU > 0.8, consecutive in source order) has to put the rows
  together. OCR boxes hug the ink, so a descender (`Workshop` beside `Denis`)
  broke both conditions and neighbouring rows were read into each other. On a
  page read whole by OCR, the rows of a list — narrow cells (up to a quarter
  of the page width) no layout region covers, at least three of them in the
  columns of another row — are levelled for the ordering alone
  (`reading_order::level_rows`); the exported boxes stay as read, and lines of
  prose side by side, the parallel stacks of a diagram (`ModalNet-21`) and
  pages with a text layer are not touched. A list of two columns is not told
  from such stacks and stays as it was.
* **Superscripts and subscripts** (#992): a space glyph the next glyph on
  the line is drawn over — its advance taken back by a negative `TJ`
  offset, so the pen is at or before the space's start when the next glyph
  lands — is dropped before the contraction
  (`textparse::drop_overprinted_spaces`), and a word that starts only on a
  baseline shift with no horizontal gap (docling-parse's
  `word_baselines_compatible`) *inside a bracket* joins the line text
  without a space while staying its own word cell (`dp_lines`). Arbortext
  sets EUR-Lex's footnote markers as `( 1 )` with cancelled spaces around a
  raised digit; the page shows `(1)`, pdftotext and pdfium read `(1)`,
  docling-parse 7.24.2 reads `( 1 )` — and `( 1 )` for a raised digit drawn
  with no spaces at all. Outside brackets docling's space stays
  (`SynthTabNet 1 .`, `1 https://…`): with no bracket test the join cost
  five groundtruth files. A space the next glyph merely kerns into, a
  trailing space before the cursor jumps to the next line, and every space
  of a rotated run (its loose boxes stack on one edge) stay. The groundtruth
  table is unchanged; one snapshot moves (a LaTeX figure's `𝐤𝑡𝑅 ]}` →
  `𝐤𝑡𝑅]}`).
* **Letter spacing set with space glyphs** (#1139): Arbortext letter-spaces
  a heading as letter, space glyph, letter, taking a fifth of each space
  back inside a word and adding one and a half between words. docling-parse
  keeps every space glyph as a character (`K P I b e z o g e n a u f …`);
  the page shows tracking and pdftotext reads `KPI bezogen auf …`. A
  stretch of single glyphs alternating with space glyphs, in which three or
  more consecutive spaces between letters are each partly taken back and
  leave one gap (within 0.25 pt), and whose other spaces are at least
  1.5 × that gap, loses those spaces (`textparse::drop_letter_spacing_spaces`);
  the letters after them are marked so the word contraction keeps the gap
  inside the word (`dp_lines::tracked_gaps`). Spaces at their own width, a
  uniformly tightened line, one character repeated and rows of digits stay
  as drawn. The groundtruth table and the snapshots are unchanged.
* **Text panels** (#157): an *uncaptioned* `picture` that is really a dense,
  wide, multi-line text panel is demoted to per-paragraph `text` regions
  instead of shipping as pixels (`assemble::recover_text_panels`); a
  captioned figure keeps its crop.
* **Tables inside pictures**: a text-less `table` cluster > 50 % under a
  picture on a digital page (a screenshot of a table) has its word crops
  OCR'd so TableFormer's grid serializes with text.
* **A heading's body labelled `page_footer`**: a one-line paragraph in the
  bottom margin directly under a `section_header` that has no other body
  (within 2.5 line heights, same column, ≥ 40 % of the page width) is that
  heading's text, not furniture — the layout model labels the bottom margin
  by position (a CV's `Languages` line: `page_footer` 0.88 vs `text` 0.49,
  fp32 and int8 alike), and Markdown drops furniture, so docling loses the
  line (`assemble::reclaim_heading_body_footers`).
* **A `text` box over smaller paragraph boxes** (#1101): a low-score
  `text` region containing higher-score `text` boxes that cover only some of
  its lines (a paragraph's continuation lines, its tail) used to keep the
  leftover lines — the first lines of unrelated paragraphs — as one block.
  The stack is rebuilt top to bottom instead: a container line or contained
  box joins the next one when its last line runs on (line gap < 1.5 line
  heights, flush left and full — ≥ 3/4 of the width, or the next word would
  not have fit — and no sentence end), every other run of
  container lines is a paragraph of its own, and the container goes
  (`assemble::split_text_containers`). Only a stack is resolved: a
  contained box under half the width is a column and leaves the container
  to cell ownership, unless it is a paragraph's wrapped last line — one
  line at the left edge, directly under a full container line, nothing
  beside it (#1107, the dotnet reference's pp. 1783 / 1820). docling's regular
  `_remove_overlapping_clusters` would merge the whole group into the
  container — reading order right, paragraph breaks lost.
* **A `text` box over whole paragraphs** (#1414): the same weak box, over
  paragraphs that each have a stronger box of their own. A model box often
  ends a point or two short of its text — a long line reaches past the right
  edge, the last line's descenders past the bottom — and the box over the
  stack covers such a line completely, so by best overlap (docling's
  `_assign_cells_to_clusters`) it took exactly those lines: the second and
  last of one paragraph, the last of the next, emitted as a paragraph of
  their own after the ones they were cut out of — every word present, the
  lines interleaved (9 of 150 generated single-column pages, int8; the
  issue's reporter measured 39 of 600 on fp32). A container line that lies
  mostly (> 0.5) inside a contained region that owns cells goes back to it,
  and a container left with nothing is dropped
  (`assemble::split_text_containers`). Line boxes that won no cell take
  nothing back, so a block the model also proposed line by line stays one
  block (`normal_4pages` p. 1, docling-exact). docling merges the
  overlapping clusters after assignment and loses the order the same way.
* **Runaway TableFormer rows**: a decode that emits `lcel` until `MAX_STEPS`
  without a row break is rejected once a row passes 256 tags and the region
  takes the geometric table path (docling ends at a 1 × 1 table there).
* **Degenerate TableFormer sequences** (docling#4592, #1000): a predicted
  OTSL with no row break at all, or one that stops within two tags of the
  1024-step budget without a final `nl` (cut mid-row), is discarded with a
  warning, as docling does. docling then emits an empty table whose
  uncovered in-box words become one text child; the port keeps its
  geometric table path for the region instead, which keeps every word and
  still yields a grid. On the corpus one region trips it: DeepSeek-V3's
  `relative_expert_load_multi_13-18` chart, over-detected as a table, whose
  decode ran to 1024 tags without closing its last row — the grid that
  scattered the axis labels across the wrong cells is now the geometric one
  (one snapshot moved; groundtruth unchanged).
* **Picture-in-table captions**: a picture inside a table that pairs with a
  caption stays a standalone figure (upstream nests it and loses the
  caption).
* **Side-by-side figure captions** (#813): a row of pictures reads as a run
  of graphics followed by the run of their captions, and docling's
  `_find_to_captions` serves only the first caption — for the others the
  caption before them breaks the run, so they stay loose text under the row.
  A caption still loose after the upstream matching, whose only separation
  from a graphic run is other captions, takes the nearest unclaimed graphic
  of that run it sits under or over (horizontal overlap, within three line
  heights; `assemble::pair_graphic_captions`). A run broken by *text* stays
  loose as upstream leaves it (2206.01062's Figure 4 behind its hash line is
  in the groundtruth that way).
* **A caption the model called `text`**: a `text` region whose words are a
  caption label — `Table 5:`, `Figure 2.1.`, `Fig. 3:`, `Listing 4:` (the
  word, a number, then `:` or `.`; `Table 5 shows…` is prose) — next to a
  graphic in reading order, overlapping it horizontally within 25 pt, is
  relabelled `caption` before the matcher runs
  (`assemble::promote_labelled_captions`). The layout model labels a long
  caption block `text` now and then (2206.01062's four-line Table 5 caption,
  `text` at 0.99), and the table then went uncaptioned in JSON / DocLang
  while the paragraph stayed loose. docling has no such rule — its own run
  of that page folds the caption into the preceding paragraph — so the
  Markdown is unchanged there and the gain is the `captions` ref.
* **DocLang picture children** are not printed (upstream's DocLang picture
  serializer prints them).

**Baseline refreshes to know about.** The PDF baselines run outside CI (they
need the models and the shim), so a `docling-core` serializer change reaches
them late: the docling-core 2.96 table-header rule (#362) and docling#4216's
header flags were applied by re-serializing docling's own committed JSON
(`tests/data/pdf/groundtruth/*.json`) — the committed `.md` is exactly that
serialization, which is what keeps the refresh auditable — and regenerating
the snapshots.

## DocLang (`.dclx`) conformance

Separate from the Markdown metric above: how close `--to dclx` gets to docling's
DocLang archive, scored on the extracted `document.xml` against the committed
groundtruth (`tests/data/pdf/groundtruth_dclx/*.dclx`). Run
`scripts/conformance/dclx_conformance.sh pdf`; sweep the tolerance with
`scripts/conformance/dclx_pdf_tol_sweep.sh`.

The archives were regenerated on 2026-12-26 with published docling 2.159.2
(docling-core 2.110.0, docling-parse 7.28.0, its default pipeline with
RapidOCR — `scripts/conformance/gen_dclx.py --force pdf`), for all 25 PDFs
of the corpus; they are DocLang 0.11. The ones before were docling 2.112's,
DocLang 0.7, for 16 of the PDFs.

**PDF avg similarity: 81 % exact · 85 % at the default ±2-grid-unit
tolerance · 86 % with the geometry ignored**, 25 PDFs (issue #32 target:
≥50 %). On the 16 PDFs that had an archive before it is 84 % at ±2, where
the old archives read 71 % (68 % before the tree's serializer, below).

**What is left is text inside pictures.** The structure agrees: the page
breaks, the tables and the pictures count the same on both sides in 24 of
the 25 files. docling's default pipeline runs OCR over a figure's
bitmap and writes each word it reads as a text item inside the `<picture>`,
with its location; docling.rs reads a picture's text only with the opt-in
`--picture-ocr`, and keeps what the text layer has there:

| PDF | text items inside pictures, docling | docling.rs | similarity (±2) |
|---|---:|---:|---:|
| `2203.01017v2` | 2,382 | 286 | 60 % |
| `2305.03393v1` | 898 | 237 | 67 % |
| `elsevier-00` | 268 | 0 | 75 % |
| `picture_classification` | 47 | 0 | 57 % |

Those four are the corpus's low scores but one: `table_misidentified_as_form`
(41 %) is a layout difference — three tables and four pictures there, two
and five here.

**The tree's serializer (#1454).** A PDF's DocLang is not written from the
flat nodes: the document's JSON export is read as an item tree and
serialized by docling-core's `DocLangDocSerializer`, ported
(`doclang_tree.rs`) — so it is docling-core's `export_to_doclang()` of our
JSON, byte for byte (held on docling's own groundtruth JSON, § DocLang in
`MIGRATION.md`). Both writers on one conversion of every corpus PDF
(`pdf_doclang_from_nodes_and_as_exported`, scored by
`scripts/conformance/pdf_doclang_score.py`, ±2, docling-parse renderer),
against docling-core 2.110's export of docling's groundtruth JSON — the
upstream files, generated without OCR, so without the picture text above:
the nodes' writer 11,046 lines off, 79 %; the tree serializer 2,291,
**89 %** (18 PDFs; `2203.01017v2` 95 %, `2206.01062` 98 %, `2305.03393v1`
96 %, `redp5110_sampled` 96 %, `multi_page` 100 %).

**Page breaks.** docling-core writes one `<page_break/>` per declared page
crossed; the count matches docling's on every file. `skipped_1page` and
`skipped_2pages` — a page that is one picture full of text — are 79 % and
82 % (56 % and 52 % against the old archives, which had no text inside a
picture).

### What the geometry tolerance is, and why it is honest

Every laid-out block in a DocLang archive carries four `<location>` provenance
tokens — its bbox as `round(512·coord/page_dim)` on a 0–511 page grid
(docling_core's `_create_location_tokens_for_bbox`). We emit the same tokens
from our layout cluster boxes (`assemble.rs`, `norm_loc`) for text, headings,
tables, pictures, list items (on `ListItem.location`), code, and the
`page_header`/`page_footer` furniture blocks. Because our heron
layout model is docling's, the boxes agree to **~1 grid unit**; the small
residual is the aspect-ratio-stretch-vs-letterbox preprocessing difference, not a
structural gap. `dclx_diff.py` therefore counts a `<location>` pair as matching
when the two values are within `DCLX_TOL` (default **2**) grid units — **text,
tags, nesting, spans, and every non-geometry line stay byte-exact, and unmatched
lines always count against the score**. The tolerance is applied **only to PDF**,
where the reference geometry comes from docling's own layout run; formats whose
geometry is read from the same source file (OOXML slides/sheets) stay exact
(`DCLX_TOL=0`). `DCLX_TOL=0` reproduces a raw `diff` line-for-line.

### Per-fixture (±2)

| PDF | diff lines | % | PDF | diff lines | % |
|---|---:|---:|---|---:|---:|
| `2203.01017v2` | 15,051 | 60 | `multi_page` | 0 | 100 |
| `2206.01062` | 480 | 94 | `newspaper-00` | 111 | 88 |
| `2305.03393v1-pg9` | 16 | 95 | `normal_4pages` | 179 | 86 |
| `2305.03393v1` | 4,782 | 67 | `picture_classification` | 351 | 57 |
| `acroform_sample` | 0 | 100 | `redp5110_sampled` | 955 | 83 |
| `amt_handbook_sample` | 13 | 96 | `right_to_left_01` | 2 | 93 |
| `base14_fonts` (+ 3 rotations) | 0 | 100 | `right_to_left_02` | 2 | 97 |
| `code_and_formula` | 30 | 87 | `right_to_left_03` | 12 | 96 |
| `docling-rs-demotion-repro` | 95 | 81 | `skipped_1page` | 123 | 79 |
| `elsevier-00` | 2,454 | 75 | `skipped_2pages` | 276 | 82 |
| `table_misidentified_as_form` | 601 | 41 | `table_mislabeled_as_picture` | 90 | 87 |

Six files are byte-exact. The ±2 figure sits one point under the
geometry-ignored one, so the coordinates are not what separates the two: the
picture text is (above), then the model-level differences that cap the
Markdown metric too — layout classification in `table_misidentified_as_form`
and `table_mislabeled_as_picture`, reading order in the two-column papers.

## VLM pipeline conformance (#153/#311 — measured)

The remote-VLM pipeline (#77, `--pipeline vlm`) has its own comparison
harness: `scripts/conformance/vlm_conformance.sh` runs the PDF corpus through
docling.rs *and* Python docling's `VlmPipeline`, both against the same
endpoint (`scripts/dev/granite_vlm_server.py` — the only server class that
keeps granite-docling's DocTags tokens intact), and reports per-fixture
whitespace-normalized similarity plus byte-exactness. Known accepted
asymmetry: each side renders pages at its own scale, so some drift is
render-induced rather than parser-induced — triage before attributing.

**A GPU for the shim is a hard requirement**: on CPU (fp32 `transformers`,
4 vCPUs) granite-docling-258M generated ~0.1 tok/s — 3.4 h for one
academic page — while both clients cap a page request at 600 s
(`--timeout` / `VLM_TIMEOUT`). Reproduce with:

```bash
python scripts/dev/granite_vlm_server.py            # on a CUDA machine
scripts/conformance/setup-docling.sh
VLM_TIMEOUT=3600 scripts/conformance/vlm_conformance.sh   # prints the table + mean
```

### Measured results (#311)

Measured 2026-09-02 against `ibm-granite/granite-docling-258M` served by the
shim on an RTX 3080 Laptop (CUDA, bf16, greedy) — both sides drove the same
server; pages take roughly 390–590 s each at this model size on that GPU:

| fixture | sim% | byte-exact |
|---|---:|---|
| 2203.01017v2.pdf | 84.2 | no |
| 2206.01062.pdf | 59.2 | no |
| 2305.03393v1-pg9.pdf | 99.8 | no |
| 2305.03393v1.pdf | 58.8 | no |
| amt_handbook_sample.pdf | 98.6 | no |
| base14_fonts.pdf | 100.0 | **yes** |
| code_and_formula.pdf | 95.5 | no |
| docling-rs-demotion-repro.pdf | 94.2 | no |
| multi_page.pdf | 99.7 | no |
| normal_4pages.pdf | 67.5 | no |
| picture_classification.pdf | 100.0 | **yes** |
| redp5110_sampled.pdf | 78.9 | no |
| right_to_left_01.pdf | 97.8 | no |
| right_to_left_02.pdf | 69.1 | no |
| right_to_left_03.pdf | 100.0 | **yes** |
| skipped_1page.pdf | 98.4 | no |
| skipped_2pages.pdf | 95.7 | no |
| table_mislabeled_as_picture.pdf | 80.9 | no |

**Mean 87.7% over 18 fixtures, 3 byte-exact** (whitespace-normalized
character similarity of the two Markdown outputs, rust vs. Python docling).

Reading the numbers:

- Two conversions of the *same* page legitimately differ: each side renders
  at its own scale (docling.rs 144 dpi, Python docling 216 dpi), and the
  model's greedy decode is exquisitely sensitive to the input pixels — most
  of the gap on the mid-range fixtures (59–85%) is the model reading the two
  renders differently (dropped/merged cells in dense tables, different line
  wraps), not a parser divergence. Three byte-exact fixtures show the
  ceiling when the model answers identically.
- The long dense-table papers (2206.01062, 2305.03393v1) sit lowest — every
  page multiplies render-induced drift, and OTSL tables amplify a single
  mis-read cell into many token differences.
- Outputs cached from runs where a client timed out mid-corpus are
  unreliable — delete `target/vlm-conformance/` after an aborted run. A few
  entries above (2203.01017v2, 2305.03393v1, redp5110_sampled) still carry
  early-run caches and read as lower bounds.

## Bedrock LLM comparison (speed + fuzzy conformance)

`scripts/conformance/bedrock_conformance.sh` benchmarks docling.rs against an
Amazon Bedrock model (Nova by default) prompted to extract each corpus PDF as
Markdown: docling.rs runs one warm CLI batch (set `DOCLING_RS_EP=cuda` for a
GPU run), Bedrock gets a timed Converse call per PDF, and both outputs score
against the committed groundtruth with a normalized line-similarity
percentage (byte-exactness is meaningless for an LLM, so both sides get the
same fuzzy metric). Needs boto3 plus `AWS_BEDROCK_REGION` /
`AWS_BEDROCK_ACCESS_KEY_ID` / `AWS_BEDROCK_SECRET_ACCESS_KEY` in the env; the
model, token cap and prompt are overridable (see the script header — note
Nova Micro is text-only per AWS docs, so PDF input may require
`AWS_BEDROCK_MODEL_ID=eu.amazon.nova-lite-v1:0`).

Measured baseline (2026-08, `eu.amazon.nova-lite-v1:0` in eu-central-1,
docling.rs on CPU with the conformance model pins) over the 14
groundtruth-scored PDFs:

| | total | per doc | mean similarity | converted |
|---|---|---|---|---|
| docling.rs (cpu) | 59.8 s | 4.3 s | **90.3 %** | 14/14 |
| nova-lite | 273.0 s | 21.0 s | 12.5 % | 13/14 |

Per file docling.rs scores 50.8–100 % (the low end is the same
`right_to_left_03` / `table_mislabeled_as_picture` tail the strict metric
tracks); Nova Lite tops out at 47.2 % (`multi_page`), returns 0 % on the RTL
fixtures, and one document failed with a `ModelErrorException` retry-please
error. A GPU run (`DOCLING_RS_EP=cuda`) shrinks the docling.rs column
roughly another order of magnitude (~0.1 s/page on a consumer RTX 3080).

## Enrichment models (opt-in)

docling's optional enrichment stages are ported behind the same flags
(`--enrich-picture-classes` / `--enrich-code` / `--enrich-formula`, docling's
`do_picture_classification` / `do_code_enrichment` / `do_formula_enrichment`)
and validated by `scripts/conformance/enrich_conformance.sh` against Python
docling 2.112's output on the enrichment fixtures
(`tests/data/pdf/groundtruth-enriched/`):

| Fixture | Check | Result |
|---|---|---|
| code_and_formula.pdf | Markdown, `--enrich-code --enrich-formula` | **byte-exact** (CodeFormulaV2's code rewrite, `JavaScript` language, formula LaTeX) |
| picture_classification.pdf | JSON classification annotation + meta | same class ranking; confidences match to ~3 decimals |

The CodeFormulaV2 export (`scripts/install/export_code_formula.py`) verifies
its three ONNX graphs' greedy decode **token-identical** to
`transformers.generate` before writing them. Its decoder also ships as a
dynamic INT8 quantization (`scripts/install/quantize_models.py
code-formula-decoder`, ~655 → ~165 MB, 4× less decoder RAM) that is preferred
automatically when present (`DOCLING_RS_FP32=1` opts out). Unlike the layout /
TableFormer INT8 models it is *near*-exact rather than byte-exact: greedy VLM
decoding has near-tie tokens that weight rounding can flip — on the fixture
the only drift is one extra blank line in the code block, and per-channel /
fp32-lm_head variants flip it identically, so the smaller per-tensor file is
kept. The conformance script gates fp32 byte-exact and allows the int8 leg
whitespace-only drift. The residual confidence drift on
the classifier comes from the crops: docling re-renders each region through
its backend at the enrichment scale, while docling.rs resizes from the existing
scale-2 page render — sub-pixel differences the classifier's softmax sees in
the third decimal, and that the VLM's argmax decoding absorbs entirely on the
fixtures.

## How the pipeline works

A pure-Rust parser (lopdf) reads the glyph layer and the page metadata, the
pure-Rust renderer draws each page to a bitmap ("The PDF stack" above); an
ONNX stack (layout detection, TableFormer, PaddleOCR) interprets it; regions
are assembled in reading order into a `DoclingDocument`. Note on OCR models: everything in this
document — snapshots, groundtruth, the conformance numbers — is measured with the
multilingual `ch_PP-OCRv3` recognition model (docling parity), which
`scripts/conformance/pdf_*.sh` pin via `DOCLING_OCR_REC_ONNX`/`DOCLING_OCR_DICT`.
The *runtime* default is the English `en_PP-OCRv3` pair (the `ch_` model glues
Latin words together); `DOCLING_RS_OCR_LANG=ch` restores the conformance model. Tables use **TableFormer** (image encoder
+ autoregressive OTSL structure decoder + cell-bbox decoder, ported and exported
to ONNX in `tableformer.rs`) on a cv2-exact preprocessed crop (`resample.rs`); the
structure + matched cell text reproduce docling's padded GitHub tables (2305-pg9
is cell-for-cell exact).

**Runaway rows (a deliberate deviation).** On dense tables under a multi-level
header (a 10 × 28 adjustment grid below three header rows) the decoder emits
`ched ched`, then `lcel` until `MAX_STEPS`, and never a row break. docling
2.129 (docling-ibm-models 4.0.3) decodes the same 1,025-tag sequence and ends
at a 1 × 1 table only because `html_to_otsl` knows colspans 2–20 and drops the
1022-wide span, after which its matcher loses 53 % of the words; the port kept
the span and emitted 1 × 1023 cells repeating the header (3 of 272 words
kept). `BboxBook` now stops once a row reaches `MAX_ROW_TAGS` (256; a 448-px
input cannot resolve that many columns, and real tables stay far below it) and
the structure is rejected, so the region takes the geometric table path: 12 ×
17 with all 272 words, and 2.8 s of decoding instead of 14.3 s. A long table
that fills `MAX_STEPS` with ordinary rows keeps its structure when the budget
ends on a row break; since docling#4592 (#1000) one cut mid-row is rejected
like a sequence with no row break at all. Snapshots 97/97
byte-identical; groundtruth unchanged.

**Heading levels (#302, opt-in).** With `--heading-hierarchy` (off by default —
everything in this document is measured with it off), a post-assembly stage
ports docling's `HeadingHierarchyModel`: section-header levels are assigned
from the PDF outline (bookmarks, fuzzily matched by title + page; a matched
list item is promoted to a heading), else legal/outline numbering, else font
style (glyph-height clustering + the conservative font-name weight/slant
parser). It runs on the assembled node stream (`heading_hierarchy.rs`,
`outline.rs`, `font_style.rs` in docling-pdf) and rewrites only heading
levels, so the default-off output — and every snapshot below — is untouched.

**Rotated scans.** Two normalization passes run before any inference, both only
on pages with no text layer (exactly the OCR set), both mapped back to
display-space geometry at assembly via `PdfPage::rotation` — the page image
(`generate_page_images`) included, which is rotated back to the display
render (#1408):

1. **`/Rotate` metadata** (`pdfium_backend::extract_page`): the page renders
   as displayed, so a declared rotation is un-rotated losslessly and
   `width`/`height` swap. Pinned by `crates/docling/tests/scanned.rs` — all
   four `/Rotate` orientations of `ocr_test.pdf` OCR byte-identically.
   This pass applies only to raster scans (#1408) — image placements
   covering at least half of the page (`bitmaps_cover_page`): a text-less
   vector drawing is authored for its `/Rotate`, so its display render is
   already upright and stays as it is, logo in the title block or not.
2. **Content-based orientation** (`orient.rs`, #225): a physically rotated
   raster (`/Rotate 0` — sideways phone photo, landscape-fed sheet) is probed
   with the recognizer itself, the classic OSD trick: take the text
   detector's boxes (#571; the projection strips without the model), rotate
   them with the page into each 90° hypothesis, recognize up to 6 of the
   widest, score by Σ(confidence × chars). An upright page early-exits after
   one probe round (≥20 chars at ≥0.90 mean confidence); a rotated hypothesis
   must read real text (≥8 chars at ≥0.55), beat upright by 1.2× *and* read
   more confidently by 0.10 to win — thin evidence (blank/line-art pages) is
   a no-op, and any probe failure degrades to "assume upright". The margin
   is what #571 needed: on projection strips a sparse form read at the same
   poor confidence every way round and the character count sent 9 of
   FUNSD's 199 upright forms sideways; on detector boxes all 199 read upright
   at ≥ 0.97 and take the early exit. The detector's boxes are kept for the
   OCR pass of an upright page, so detection still runs once. Scores are
   deterministic (single-threaded rec, fixed probe selection), so snapshots
   hold. `DOCLING_RS_OCR_ORIENTATION=off` disables the pass;
   `DOCLING_RS_DEBUG=1` prints per-hypothesis scores. Pinned by the
   `ocr_test_raster*` fixtures (the same lossless raster physically rotated
   inside the page): all four convert byte-identically.

### Text reconstruction: a pure-Rust PDF text parser (default)

The byte-exact ceiling was the **text extractor** — pdfium's *rendered* glyph
boxes diverge from docling's own `docling-parse` C++ parser at exactly the points
that drive conformance (generated spaces, combining marks, ligature/fraction
positioning). The pipeline now ships a **pure-Rust text parser** (`textparse.rs`,
on `lopdf`) that reconstructs each glyph's box from the *font's own advance
widths* and the PDF text/graphics matrices — the same information docling-parse
uses. It is the **only** text layer (the pdfium fallback it once had was measured
to add nothing on any corpus page and removed): a page it reads no text from
is a scanned page for the OCR path. The parser supplies **all** text — prose, the **word cells**
TableFormer matches against, and **code cells**.

The parser handles Type0/CID + Identity-H, Adobe's predefined code → CID CMaps
(`GBK-EUC-H`, `90ms-RKSJ-H`, …, split by their codespace, #1292), and simple Type1/TrueType fonts,
ToUnicode CMaps (`bfchar`/`bfrange`), WinAnsi/MacRoman + `/Differences`
encodings, **Form XObject recursion** (`Do` — bulk body text in heavy PDFs lives
inside a form; 2206 p1 was dropping ~9000 chars), a **glyph-name fallback**
(docling-parse 7.24 keeps an unknown code-like name as text, `SM590000`), and
**unmapped glyphs as U+FFFD** (#1003, docling#5070): a painted glyph no
source maps to Unicode — a bare glyph-index name (`/g115`), a code a
composite font's ToUnicode lacks, a NUL a ToUnicode maps to — reads `�`, so
the loss stays visible and the text-quality score counts it instead of the
glyph silently vanishing (`mL⁻¹` reading `mL1`); one whose embedded program
paints nothing is a space and a word boundary, as docling-parse reads it.
A CJK composite font without ToUnicode reads through Adobe's CID tables
first (#1039). One deliberate difference: a composite font with neither a
ToUnicode nor a collection table reads `�` where docling-parse takes the CID
as a code point (redp5110's list bullet, CID 114, reads `r` there) — and an
**overprint dedup** — docling-parse 7.28's (docling-parse#490, #1291;
7.26's docling-parse#367 before it, #1151): a line painted again at its
place or right after itself, a band of a line repainted through a clip, a
stroke over its fill, a show repeated under one translation, a glyph the same
show steps back over (a kashida elongation re-stamped on itself —
right_to_left_02; the half-advance window keeps 0.5 pt text's doubled
letters), faux bold at the corners of a small square, and a word or line
drawn again within `min(0.5, 0.1 × its size)` after the contraction, so a
block re-stamped for weight or printed twice reads once — and a different
word drawn over this one keeps its letters.
A char-frequency validator (`scripts/test/parser_completeness.py`) confirms nothing is
silently skipped.

Its cells feed the ported **docling-parse line sanitizer** (`dp_lines.rs`, from
`src/parse/page_item_sanitators/cells.h`): a 3-pass corner-distance contraction
(LTR → RTL → LTR-reverse) with `merge_with` space insertion (one space when the
gap exceeds 0.33×avg-char-width, plus literal space glyphs), `enforce_same_font`
(fonts compared by docling-parse's font name — `/FontDescriptor/FontName`, `/Name`,
`/BaseFont` — not by the page's resource key, so one face bound as `/F1` and
re-encoded as `/F2` is one font and a word drawn across the two stays whole, #728),
ligature recomposition, and loose-box geometry, with the Euclidean corner gap on the
parser's boxes (matching docling).

**Word cells** come from a second contraction over the same char cells
(`create_word_cells`, the parity table above): the word factors
(adjacency gate 0.33, space threshold 2 × 0.33) with space glyphs as hard
word-boundary barriers erased after the contraction — verified against the installed
docling-parse oracle (redp5110 pages byte-exact). These are the per-word
tokens TableFormer matches against table-grid cells. **Code cells** come from the parser too,
via a gap-based grouping (`Grouping::CodeGap`): the parser emits no space glyphs
(a source space is a positioning gap), so a word breaks wherever the inter-glyph
gap exceeds ~0.25× the line height, with no punctuation glue — `et al. 2000`
keeps its space while `add(a,` / `b)` stay joined. `code_and_formula` is byte-exact
(`function add(a, b) { return a + b; }`).

Other text/serializer/layout fixes matching docling: markdown escaping (`_`→`\_`,
then HTML-escape `&`/`<`/`>`), typographic-punctuation normalization
(`’`→`'`, `–`/`—`→`-`, `“”`→`"`, or `'` for Hangul fonts), `@`-glue
(`mAP @0.5`), wrap dehyphenation, paragraph-continuation merging across
column/page breaks, band-aware two-column reading order, **false-picture
suppression** (empty low-confidence margin boxes on text pages), and
**page-number-first** ordering.

## Remaining blockers

What the table above leaves, by kind (#60–#63 tracked the model-level ones
and are closed with these residuals):

1. **TableFormer structure on hard crops** (#60). The matcher is docling's
   (`tf_match.rs`, `MatchingPostProcessor` with docling-ibm-models 4.0.1's
   orphan fallbacks, verified against docling's Python post-processor on
   identical inputs through `DOCLING_RS_TF_MATCH_DUMP`); what differs is the
   OTSL tag stream itself on a few crops (multi-row headers, spans), and one
   structure difference cascades through the padded columns.
   `DOCLING_RS_TF_SIMPLE_MATCH=1` reverts to the pre-port matcher.
2. **Layout classification** (#61). docling's `LayoutPostprocessor` is
   ported (the parity table above); what remains is the model's own reading
   of borderline regions — `table_mislabeled_as_picture`'s over-detected
   survey.
3. **Reading order on dense pages** (#62): title-page author blocks, and
   paragraph pairs in a two-column body (`elsevier-00`).
4. **Text-layer details docling-parse decides differently**: line-end hyphen
   fusion, soft hyphens, the bullet glyph mappings (redp5110's CID `r`), the spacing of monospace punctuation, docling-parse
   7.25's em-based word gap (docling-parse#437; our gap is 7.24's adaptive
   one with the #921 clip), and the last part of its font decoding
   (docling-parse#431): a symbolic font's code that no table resolves
   reads as a glyph marker there, its Latin-table letter here.
5. **Features not ported yet**: AcroForm form fields (`extract_form_fields`,
   `acroform_sample`), hyperlinks on page headers/footers
   (`_match_hyperlink`; every other text label since #1388, section
   headers since #1397, the parity table above).
6. **The model-input renderer** (#478). The default build renders with the
   pure-Rust renderer, mean |Δ| ≈ 1 / 255 against docling-parse's — close,
   not identical, so heron's borderline labels move on the ML-borderline
   fixtures ("The PDF stack" above: 75/101 snapshots exact and 647
   groundtruth lines against the shim's 101/101 and 511). Closing it means Blend2D's 8-bit coverage values.

Performance — the parallelism, the profiling notes, INT8, GPU providers,
ONNX Runtime upgrades — lives in [`PERFORMANCE.md`](PERFORMANCE.md).
