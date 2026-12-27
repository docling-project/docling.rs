#!/usr/bin/env bash
#
# Per-PDF byte-conformance of the Rust pipeline vs the committed docling
# groundtruth (tests/data/pdf/groundtruth/*.md). Unlike conformance.sh this needs
# no docling install — it diffs against the checked-in reference. Use it to track
# how many groundtruth PDFs are byte-for-byte exact (see docs/PDF_CONFORMANCE.md).
#
# Usage: scripts/conformance/pdf_groundtruth.sh [--check | --write] [BASELINE]
#
#   --check  compare every file's diff-line count with BASELINE (default
#            tests/snapshots/pdf_groundtruth.tsv) and exit 1 when any file
#            is worse, better, missing or new — a ratchet: a regression fails
#            the PR, and so does an improvement until the baseline records it,
#            so the bar never slides back unnoticed (pdf-conformance.yml).
#   --write  rewrite BASELINE from this run.
#
# The baseline is the docling-parse renderer's (the default here, as in CI);
# a DOCLING_RS_RENDERER=rust run scores differently and is not checked.

set -euo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../.."

MODE=report
BASELINE=tests/snapshots/pdf_groundtruth.tsv
case "${1:-}" in
  --check) MODE=check ;;
  --write) MODE=write ;;
  "") ;;
  *) echo "usage: $0 [--check | --write] [BASELINE]" >&2; exit 2 ;;
esac
[ $# -ge 2 ] && BASELINE="$2"
if [ "$MODE" = check ] && [ ! -f "$BASELINE" ]; then
  echo "no baseline at $BASELINE (create it with $0 --write)" >&2
  exit 2
fi

# Pin the snapshot-baseline pixel path: the scalar image-crate resize (the
# committed snapshots were generated with it; the SIMD default differs by
# ±1/255 per pixel, enough to flip borderline table cells).
export DOCLING_RS_SLOW_RESIZE="${DOCLING_RS_SLOW_RESIZE:-1}"
export DOCLING_LAYOUT_ONNX="${DOCLING_LAYOUT_ONNX:-$(pwd)/.models/layout_heron.onnx}"
export DOCLING_OCR_REC_ONNX="${DOCLING_OCR_REC_ONNX:-$(pwd)/.models/ocr_rec.onnx}"
export DOCLING_OCR_DICT="${DOCLING_OCR_DICT:-$(pwd)/.models/ppocr_keys_v1.txt}"
# The text detector (#429) is part of the OCR baseline: without it bitmap
# pages lose every line the layout model gave no region, and the image /
# figure snapshots change.
export DOCLING_OCR_DET_ONNX="${DOCLING_OCR_DET_ONNX:-$(pwd)/.models/ocr_det.onnx}"
# Optional: falls back to geometric table reconstruction if missing.
export DOCLING_TABLEFORMER_ENCODER="${DOCLING_TABLEFORMER_ENCODER:-$(pwd)/.models/tableformer/encoder.onnx}"
export DOCLING_TABLEFORMER_DECODER="${DOCLING_TABLEFORMER_DECODER:-$(pwd)/.models/tableformer/decoder.onnx}"
export DOCLING_TABLEFORMER_BBOX="${DOCLING_TABLEFORMER_BBOX:-$(pwd)/.models/tableformer/bbox.onnx}"
# The model inputs are rendered by docling-parse's renderer (#478), like the
# docling that wrote the groundtruth (its default backend since 2.123). The
# baselines are that renderer's, so its absence is an error here, not the
# quiet Rust-renderer fallback the `auto` default gives a plain checkout; run
# with DOCLING_RS_RENDERER=rust (or pdfium) to score that path against the
# same files.
export DOCLING_RS_RENDERER="${DOCLING_RS_RENDERER:-docling-parse}"
export DOCLING_PARSE_RENDER_LIB="${DOCLING_PARSE_RENDER_LIB:-$(pwd)/.docling-parse/lib}"
if [ "$DOCLING_RS_RENDERER" = docling-parse ]; then
  for f in "$DOCLING_PARSE_RENDER_LIB"/libdparse_render.*; do
    [ -e "$f" ] || { echo "MISSING: $DOCLING_PARSE_RENDER_LIB/libdparse_render.so  (run scripts/install/build_docling_parse_render.sh, or DOCLING_RS_RENDERER=rust)"; exit 1; }
  done
fi

# DOCLING_RS_BUILD_FEATURES: see scripts/_common.sh (a `cuda` run keeps its build).
cargo build --release --quiet -p docling-cli \
  ${DOCLING_RS_BUILD_FEATURES:+--features "$DOCLING_RS_BUILD_FEATURES"}
BIN=./target/release/docling-rs
# Upstream generates tests/data/pdf/groundtruth with `do_ocr=False`
# (tests/test_e2e_conversion.py: layout + TableFormer with cell matching, no
# OCR) and serializes it with `export_to_markdown(compact_tables=True)`
# (tests/verify_utils.py), so the pipeline runs the same way — layout and
# tables, never OCR, unpadded `| - |` tables.
BIN_ARGS=(--skip-ocr --compact-tables)

# Collapse whitespace runs to a single space (and trim) so a spacing-only diff —
# e.g. docling's spurious double space in amt's `up to  1 / 4`, where our
# single-spaced rendering is the more faithful one — counts as a normalized match.
norm() { sed -E 's/[[:space:]]+/ /g; s/^ +//; s/ +$//'; }

exact=0
nmatch=0
total=0
results="$(mktemp)"
trap 'rm -f "$results"' EXIT
printf "%-34s %14s\n" "PDF" "DIFF-LINES"
printf "%-34s %14s\n" "---" "----------"
for gt in tests/data/pdf/groundtruth/*.md; do
  stem="$(basename "$gt" .md)"
  src="tests/data/pdf/sources/$stem.pdf"
  [[ -f "$src" ]] || continue
  total=$((total + 1))
  # A conversion that fails scores as a regression of every line, never
  # as a pass: its output is the marker alone.
  out="$("$BIN" "${BIN_ARGS[@]}" "$src" 2>/dev/null || echo '<ERROR>')"
  # Strict comparison, trailing-newline-insensitive; one changed line counts as 2.
  d="$(diff <(printf '%s' "$out") <(printf '%s' "$(cat "$gt")") | grep -cE '^[<>]' || true)"
  # Whitespace-normalized comparison.
  dn="$(diff <(printf '%s' "$out" | norm) <(printf '%s' "$(cat "$gt")" | norm) | grep -cE '^[<>]' || true)"
  if [[ "$d" -eq 0 ]]; then
    exact=$((exact + 1))
    nmatch=$((nmatch + 1))
    mark="EXACT"
  elif [[ "$dn" -eq 0 ]]; then
    nmatch=$((nmatch + 1))
    mark="$d (ws-ok)"
  else
    mark="$d"
  fi
  printf "%-34s %14s\n" "$stem" "$mark"
  printf '%s\t%s\n' "$stem" "$d" >>"$results"
done
echo
echo "Fully conformant (strict):     $exact / $total"
echo "Whitespace-normalized matches: $nmatch / $total"

baseline_header() {
  echo "# Per-PDF diff lines against tests/data/pdf/groundtruth (0 = byte-exact),"
  echo "# docling-parse renderer. The PR gate (pdf-conformance.yml) fails when a"
  echo "# file moves either way; refresh after an intended change with"
  echo "#   scripts/conformance/pdf_groundtruth.sh --write"
}

if [ "$MODE" = write ]; then
  { baseline_header; sort "$results"; } >"$BASELINE"
  echo "wrote $BASELINE"
elif [ "$MODE" = check ]; then
  echo
  # Worse, better, new and vanished files are all failures (see the usage).
  if ! awk -F'\t' '
      NR == FNR { if ($0 !~ /^#/ && NF == 2) base[$1] = $2; next }
      { seen[$1] = 1
        if (!($1 in base)) { printf "NEW       %-28s %s diff lines (not in the baseline)\n", $1, $2; bad = 1; next }
        if ($2 + 0 > base[$1] + 0) { printf "WORSE     %-28s %s -> %s diff lines\n", $1, base[$1], $2; bad = 1 }
        else if ($2 + 0 < base[$1] + 0) { printf "BETTER    %-28s %s -> %s diff lines (record it: --write)\n", $1, base[$1], $2; bad = 1 } }
      END { for (f in base) if (!(f in seen)) { printf "MISSING   %-28s (in the baseline, not scored)\n", f; bad = 1 }
            exit bad }' "$BASELINE" "$results"; then
    echo "groundtruth differs from $BASELINE — a regression fails; an intended change"
    echo "is recorded with: scripts/conformance/pdf_groundtruth.sh --write"
    exit 1
  fi
  echo "groundtruth matches $BASELINE on all $total files"
fi
