#!/usr/bin/env bash
#
# One local run of the numbers the docs quote — conformance and performance —
# on the CPU, on CUDA, or both. A driver over the scripts that already measure
# each piece; it builds what a section needs, runs them in order, keeps every
# log and writes one report.
#
#   scripts/test/local_measure.sh [cpu|cuda|all] [options]      # default: cpu
#
#   --perf / --conformance   only that half (default: both)
#   --runs N                 timed runs per file (default 5)
#   --no-python              skip everything that needs Python docling
#   --all-pdfs               warm timings over every corpus PDF, not the
#                            fifteen representative ones (long: ~1 h on CPU)
#   --only REGEX             only the files whose name matches (the warm
#                            PDFs and the fixtures timed against docling)
#   --against BIN            another docling-rs binary (an older release, a
#                            build of master) timed beside this tree's, the
#                            two interleaved round by round
#   --quick                  three PDFs, two runs, no Python: a smoke run
#   --out DIR                default bench-local/<UTC time>
#
# cpu  — the default build, what a user without a GPU gets:
#   conformance  PDF snapshots (pdf_conformance.sh), the groundtruth ratchet
#                (pdf_groundtruth.sh --check), the DocLang archives
#                (dclx_conformance.sh), the declarative sweep against the
#                installed docling (full_conformance.py)
#   performance  the README's eight fixtures against Python docling held to
#                the CPU (performance.sh, DOCLING_DEVICE=cpu), and warm
#                per-PDF timings (`--bench-warm`)
# cuda — a `--features cuda` build (DOCLING_RS_BUILD_FEATURES=cuda for every
#        script this calls, so none of them rebuilds the default binary under
#        a run that says cuda):
#   preflight    the build is asked for CUDA and must say it registered it —
#                a request the binary cannot serve converts on the CPU and
#                would be measured as a GPU
#   performance  gpu_benchmark.sh (cpu vs cuda per PDF, output equivalence),
#                warm per-PDF timings on both providers, peak GPU memory, and
#                the PDF fixture against Python docling on CUDA
#   conformance  the same three PDF scripts under DOCLING_RS_EP=cuda, as
#                reports: the baselines are the CPU's (INT8 layout, CPU
#                kernels), so drift here is the provider's, not a regression
#
# Needs: the models and, for conformance, the docling-parse shim — both
# fetched when missing (scripts/install/download_dependencies.sh
# --with-docling-parse) — GNU time, `uv` for the Python side; for cuda, an NVIDIA driver with CUDA 12/13 + cuDNN
# (docs/MODELS.md "GPU execution providers"). Switching between the two
# builds relinks the binary (a minute or two), nothing more.
#
# Timings on a shared or busy machine wander by 10–20 %: close the browser,
# and read a difference smaller than that as no difference.

set -uo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../.."
source scripts/_common.sh

MODE=cpu
DO_PERF=0; DO_CONF=0
RUNS=5; ROUNDS=3
PYTHON=1; ALL_PDFS=0; ONLY=""; AGAINST=""; OUT=""; QUICK=0
while [ $# -gt 0 ]; do
  case "$1" in
    cpu | cuda | all) MODE=$1 ;;
    --perf) DO_PERF=1 ;;
    --conformance) DO_CONF=1 ;;
    --runs) RUNS=$2; shift ;;
    --no-python) PYTHON=0 ;;
    --all-pdfs) ALL_PDFS=1 ;;
    --only) ONLY=$2; shift ;;
    --against) AGAINST=$(realpath "$2"); shift ;;
    --quick) QUICK=1 ;;
    --out) OUT=$2; shift ;;
    -h | --help) sed -n '2,/^$/p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
  esac
  shift
done
[ "$DO_PERF$DO_CONF" = 00 ] && { DO_PERF=1; DO_CONF=1; }
[ -n "$AGAINST" ] && [ ! -x "$AGAINST" ] && { echo "--against: $AGAINST is not an executable" >&2; exit 2; }
if [ "$QUICK" = 1 ]; then RUNS=2; ROUNDS=2; PYTHON=0; fi

OUT="${OUT:-bench-local/$(date -u +%Y%m%d-%H%M%S)}"
mkdir -p "$OUT"
OUT=$(realpath "$OUT")
REPORT="$OUT/report.md"
BIN="$WORKSPACE_DIR/target/release/docling-rs"
DEFAULT_BIN="$OUT/docling-rs-default"
export DOCLING_RS_MODELS_DIR="${DOCLING_RS_MODELS_DIR:-$WORKSPACE_DIR/.models}"

# The PDFs timed warm: one-page text, pictures, formulas, a newspaper, RTL,
# scans, and the long papers — or the whole corpus (--all-pdfs).
PDFS=(
  pdf/sources/amt_handbook_sample.pdf pdf/sources/picture_classification.pdf
  pdf/sources/code_and_formula.pdf pdf/sources/newspaper-00.pdf
  pdf/sources/right_to_left_03.pdf scanned/sources/ocr_test.pdf
  pdf/sources/multi_page.pdf pdf/sources/normal_4pages.pdf
  scanned/sources/nemotron_multipage.pdf pdf/sources/2305.03393v1.pdf
  pdf/sources/2206.01062.pdf pdf/sources/2203.01017v2.pdf
  pdf/sources/redp5110_sampled.pdf pdf/sources/elsevier-00.pdf
  pdf/sources/skipped_2pages.pdf
)
[ "$QUICK" = 1 ] && PDFS=(pdf/sources/amt_handbook_sample.pdf pdf/sources/code_and_formula.pdf pdf/sources/multi_page.pdf)
if [ "$ALL_PDFS" = 1 ]; then
  PDFS=()
  for f in tests/data/pdf/sources/*.pdf tests/data/scanned/sources/*.pdf; do
    [ -e "$f" ] && PDFS+=("${f#tests/data/}")
  done
fi

# The fixtures of the README's performance table (performance.sh, one each),
# and the PDFs timed against docling on CUDA (the declarative formats use no
# GPU on either side).
FIXTURES=(
  pdf/sources/picture_classification.pdf docx/sources/docx_rich_tables_01.docx
  html/sources/wiki_duck.html jats/sources/elife-56337.nxml
  xlsx/sources/xlsx_04_inflated.xlsx pptx/sources/powerpoint_with_image.pptx
  md/sources/wiki.md csv/sources/csv-comma.csv
)
GPU_FIXTURES=(pdf/sources/picture_classification.pdf pdf/sources/2305.03393v1.pdf)
if [ -n "$ONLY" ]; then
  only() { # <array name>: keep the entries whose file name matches
    local -n list=$1
    local kept=() f
    for f in "${list[@]}"; do [[ "$(basename "$f")" =~ $ONLY ]] && kept+=("$f"); done
    list=("${kept[@]}")
  }
  only PDFS; only FIXTURES; only GPU_FIXTURES
fi

say() { printf '%s\n' "$*" | tee -a "$REPORT"; }
note() { printf '>> %s\n' "$*" >&2; }

# Run a step into its own log; one line in the report says how it ended.
# `step <label> <log name> <command…>` — the status is returned, never fatal.
step() {
  local label=$1 log="$OUT/$2"; shift 2
  note "$label …"
  local t0=$SECONDS rc=0
  "$@" >"$log" 2>&1 || rc=$?
  local took=$((SECONDS - t0))
  if [ "$rc" -eq 0 ]; then
    say "- $label: ok (${took}s) — \`$(basename "$log")\`"
  else
    say "- $label: **exit $rc** (${took}s) — \`$(basename "$log")\`"
  fi
  return "$rc"
}
# The last line of a log matching a pattern, as an indented report line.
quote() { # <log name> <grep -E pattern>
  local line
  line=$(grep -aE "$2" "$OUT/$1" 2>/dev/null | tail -n "${3:-1}")
  [ -n "$line" ] && printf '%s\n' "$line" | sed 's/^/      /' | tee -a "$REPORT"
  return 0
}

header() {
  {
    echo "# docling.rs — local measurement ($MODE)"
    echo
    echo '```'
    date -u +"%Y-%m-%d %H:%M UTC"
    echo "tree: $(git describe --tags --always --dirty 2>/dev/null) ($(git rev-parse --abbrev-ref HEAD 2>/dev/null))"
    rustc --version 2>/dev/null
    grep -m1 "model name" /proc/cpuinfo 2>/dev/null | sed 's/model name[[:space:]]*: //'
    echo "$(nproc) logical cores, $(awk '/MemTotal/ {printf "%.0f GB RAM", $2 / 1048576}' /proc/meminfo 2>/dev/null)"
    if command -v nvidia-smi >/dev/null 2>&1; then
      nvidia-smi --query-gpu=name,driver_version,memory.total --format=csv,noheader 2>/dev/null
    else
      echo "nvidia-smi: not found"
    fi
    echo "runs per file: $RUNS · warm rounds: $ROUNDS"
    # Every knob the run inherits, so two reports can be told apart.
    env | grep -E '^DOCLING_(RS_|[A-Z_]*ONNX|DEVICE)' | grep -v '^DOCLING_RS_MODELS_DIR=' | sort | sed 's/^/env: /'
    [ -n "$AGAINST" ] && echo "against: $AGAINST ($("$AGAINST" --version 2>/dev/null | head -1))"
    echo '```'
    echo
  } | tee "$REPORT"
}

# The models, which everything needs, and the docling-parse shim, which the
# conformance half needs (its baselines are that renderer's). What is missing
# is fetched — the download script skips what is already there; without a
# shim after that, conformance is left out and the performance half runs.
assets_ready() {
  local need=() f
  for f in .models/layout_heron.onnx .models/tableformer/encoder.onnx; do
    [ -e "$f" ] || need=(models)
  done
  has_shim() { ls .docling-parse/lib/libdparse_render.* >/dev/null 2>&1; }
  [ "$DO_CONF" = 1 ] && ! has_shim && need+=(shim)
  if [ ${#need[@]} -gt 0 ]; then
    note "fetching: ${need[*]} (scripts/install/download_dependencies.sh --with-docling-parse)"
    bash scripts/install/download_dependencies.sh --with-docling-parse >"$OUT/download.log" 2>&1 ||
      say "download_dependencies.sh failed — see \`download.log\`"
  fi
  for f in .models/layout_heron.onnx .models/tableformer/encoder.onnx; do
    [ -e "$f" ] || { say "MISSING $f — run scripts/install/download_dependencies.sh"; return 1; }
  done
  if [ "$DO_CONF" = 1 ] && ! has_shim; then
    say "No docling-parse renderer (\`.docling-parse/lib/libdparse_render.*\`) and none could be fetched for this"
    say "platform: the conformance steps are skipped — their baselines are that renderer's."
    say "(\`scripts/install/download_dependencies.sh --with-docling-parse\` fetches it,"
    say "\`scripts/install/build_docling_parse_render.sh\` builds it; see \`download.log\`.)"
    say ""
    DO_CONF=0
  fi
  [ "$DO_PERF$DO_CONF" != 00 ]
}

# The docling-parse renderer draws a font that has no program in the PDF (the
# standard 14) with a host font, looked up in the system font directories and
# ~/.fonts — Liberation first. The baselines are renders with Liberation:
# with another face in its place (DejaVu on a bare desktop) the rotated
# base-14 fixture loses a heading, one snapshot and one groundtruth file.
fonts_note() {
  local d
  for d in /usr/share/fonts /usr/local/share/fonts "$HOME/.fonts"; do
    [ -d "$d" ] && find "$d" -name 'LiberationSans-Regular.ttf' 2>/dev/null | grep -q . && return 0
  done
  say "Note: no Liberation fonts in /usr/share/fonts, /usr/local/share/fonts or ~/.fonts. The docling-parse"
  say "renderer draws PDFs without embedded fonts in whatever it finds instead, and the baselines were"
  say "rendered with Liberation: expect \`base14_fonts_rot90\` to drift (one heading read as text) in the"
  say "snapshots and in the groundtruth ratchet. \`sudo apt install fonts-liberation\`, or copy the family"
  say "into \`~/.fonts\`."
  say ""
}

build() { # "" | cuda
  export DOCLING_RS_BUILD_FEATURES=$1
  local what=${1:-default}
  step "build ($what)" "build-$what.log" build_rust_release
}

# Warm conversion per PDF, startup excluded (`--bench-warm`), for a list of
# `label|provider|binary` entries: every entry is timed once per round, the
# rounds interleaved so a busy minute lands on all of them, and the report
# gives each entry's minimum and median over the rounds.
warm_table() { # <name> <entry…>
  local name=$1; shift
  local raw="$OUT/warm-$name.tsv" f r e label ep bin t
  : >"$raw"
  for f in "${PDFS[@]}"; do
    [ -e "tests/data/$f" ] || continue
    note "warm $name: $(basename "$f")"
    for r in $(seq "$ROUNDS"); do
      for e in "$@"; do
        IFS='|' read -r label ep bin <<<"$e"
        t=$(DOCLING_RS_EP="$ep" "$bin" --bench-warm "$RUNS" "tests/data/$f" 2>/dev/null | tail -1)
        printf '%s\t%s\t%s\t%s\n' "$(basename "$f")" "$label" "$r" "${t:-fail}" >>"$raw"
      done
    done
  done
  python3 - "$raw" "$@" <<'PY' | tee -a "$REPORT"
import statistics as st, sys
raw, entries = sys.argv[1], [e.split("|")[0] for e in sys.argv[2:]]
times, files = {}, []
for line in open(raw):
    f, label, _, t = line.rstrip("\n").split("\t")
    if f not in files:
        files.append(f)
    try:
        times.setdefault((f, label), []).append(float(t))
    except ValueError:
        pass
head = "| PDF |" + "".join(f" {e} min | {e} median |" for e in entries)
if len(entries) > 1:
    head += f" {entries[0]} ÷ {entries[-1]} (median) |"
print(head)
print("|---|" + "---:|" * (2 * len(entries) + (len(entries) > 1)))
for f in files:
    row = f"| {f} |"
    for e in entries:
        v = times.get((f, e))
        row += f" {min(v):.3f} s | {st.median(v):.3f} s |" if v else " fail | fail |"
    a, b = times.get((f, entries[0])), times.get((f, entries[-1]))
    if len(entries) > 1:
        row += f" {st.median(a) / st.median(b):.2f}× |" if a and b else " — |"
    print(row)
PY
  say ""
}

# Python docling in .venv-compare, installed on first use — tried once a run,
# its output in a log of its own (a failed dependency resolution prints
# hundreds of lines), and one line in the report when it is not there.
PYTHON_STATE=""
python_ready() {
  if [ -z "$PYTHON_STATE" ]; then
    note "Python docling (.venv-compare) …"
    if ensure_docling >"$OUT/python-setup.log" 2>&1; then
      PYTHON_STATE=ok
      say "- $("$PYBIN" - 2>/dev/null <<'PY'
from importlib.metadata import version, PackageNotFoundError
def v(name):
    try:
        return version(name)
    except PackageNotFoundError:
        return "-"
line = f"Python docling {v('docling')} (docling-core {v('docling-core')}, docling-parse {v('docling-parse')})"
try:
    import torch
    line += f", torch {torch.__version__}, cuda available: {torch.cuda.is_available()}"
except Exception:
    line += ", torch: not installed"
print(line)
PY
)"
      say ""
    else
      PYTHON_STATE=missing
      say "- Python docling could not be installed — the comparisons against it are skipped (\`python-setup.log\`):"
      grep -aE '^(error|hint):' "$OUT/python-setup.log" | tail -3 | cut -c1-200 | sed 's/^/      /' | tee -a "$REPORT"
      say ""
    fi
  fi
  [ "$PYTHON_STATE" = ok ]
}

# performance.sh on each fixture, and one row per fixture in the report.
versus_python() { # <tag> <fixture…>
  local tag=$1; shift
  local f name log
  [ $# -gt 0 ] || { say "(no fixture selected)"; say ""; return 0; }
  python_ready || return 0
  say "| fixture | end-to-end | peak memory | warm conversion | python e2e | rust e2e |"
  say "|---|---:|---:|---:|---:|---:|"
  for f in "$@"; do
    name=$(basename "$f"); log="$OUT/perf-$tag-$name.log"
    note "performance.sh ($tag): $name"
    bash scripts/test/performance.sh "tests/data/$f" "$RUNS" >"$log" 2>&1 || true
    python3 - "$log" "$name" <<'PY' | tee -a "$REPORT"
import re, sys
text = open(sys.argv[1], errors="replace").read()
def find(pattern):
    m = re.search(pattern, text)
    return m.group(1) if m else "n/a"
e2e = find(r"wall-time speedup \(avg\):\s+(\S+)x")
mem = find(r"peak-memory ratio:\s+(\S+)x")
warm = find(r"warm-conversion speedup:\s+(\S+)x")
py = re.search(r"docling \(python\)\s+\d+\s+\S+\s+(\S+)\s+\S+\s+(\S+ MB)", text)
rs = re.search(r"docling\.rs \(rust\)\s+\d+\s+\S+\s+(\S+)\s+\S+\s+(\S+ MB)", text)
cell = lambda m: f"{m.group(1)}, {m.group(2)}" if m else "n/a"
print(f"| {sys.argv[2]} | {e2e}× | {mem}× | {warm}× | {cell(py)} | {cell(rs)} |")
PY
  done
  say ""
  say "(docling ÷ docling.rs: bigger is better for docling.rs. e2e columns: average wall time, peak RSS.)"
  say ""
}

conformance_pdf() { # <tag> — the three PDF scripts; under cuda as reports
  local tag=$1 check=--check
  fonts_note
  [ "$tag" = cuda ] && check=""
  # The regenerated tree is kept, so a drifted file can be diffed.
  step "PDF snapshots" "conf-$tag-pdf-snapshots.log" \
    env PDF_CONFORMANCE_OUT="$OUT/snapshots-$tag" bash scripts/conformance/pdf_conformance.sh
  quote "conf-$tag-pdf-snapshots.log" '^PDF snapshot conformance'
  if grep -aqE '^  [^ ]+\.md +[0-9A-Z]+$' "$OUT/conf-$tag-pdf-snapshots.log" 2>/dev/null; then
    say "      drifted (diff lines) — \`diff tests/snapshots/<file> $(basename "$OUT")/snapshots-$tag/<file>\`:"
    quote "conf-$tag-pdf-snapshots.log" '^  [^ ]+\.md +[0-9A-Z]+$' 12
  fi
  # shellcheck disable=SC2086
  step "PDF groundtruth${check:+ (ratchet)}" "conf-$tag-pdf-groundtruth.log" \
    bash scripts/conformance/pdf_groundtruth.sh $check
  quote "conf-$tag-pdf-groundtruth.log" 'Fully conformant|Whitespace-normalized|groundtruth matches|groundtruth differs' 3
  quote "conf-$tag-pdf-groundtruth.log" '^(WORSE|BETTER|NEW|MISSING) ' 12
  step "DocLang archives (PDF)" "conf-$tag-dclx-pdf.log" bash scripts/conformance/dclx_conformance.sh pdf
  quote "conf-$tag-dclx-pdf.log" 'avg similarity' 2
}

section_cpu() {
  say "## CPU (default build)"
  say ""
  unset DOCLING_RS_EP
  build "" || { say "the default build failed — see build-default.log"; return 1; }
  # The cuda build replaces target/release/docling-rs: a copy of this one is
  # timed beside it there (the runtime is linked in, the copy stands alone).
  cp "$BIN" "$DEFAULT_BIN"
  say ""
  if [ "$DO_CONF" = 1 ]; then
    say "### Conformance"
    say ""
    conformance_pdf cpu
    step "DocLang archives (other formats)" "conf-cpu-dclx.log" bash -c '
      fmts=$(ls -d tests/data/*/groundtruth_dclx 2>/dev/null | cut -d/ -f3 | grep -vx pdf | tr "\n" " ")
      bash scripts/conformance/dclx_conformance.sh $fmts'
    quote conf-cpu-dclx.log 'avg similarity' 2
    if [ "$PYTHON" = 1 ] && python_ready; then
      step "declarative sweep against the installed docling" conf-cpu-declarative.log \
        env DOCLING_RS_BIN="$BIN" "$PYBIN" scripts/conformance/full_conformance.py
      say '      (per-format table: `conf-cpu-declarative.log`; rows: `target/full_conformance.json`)'
    fi
    say ""
  fi
  if [ "$DO_PERF" = 1 ]; then
    say "### Performance"
    say ""
    if [ "$PYTHON" = 1 ]; then
      say "Against Python docling on the CPU (\`DOCLING_DEVICE=cpu\`), $RUNS runs:"
      say ""
      DOCLING_DEVICE=cpu versus_python cpu "${FIXTURES[@]}"
    fi
    say "Warm conversion (pipeline loaded once), best and median of $ROUNDS rounds of $RUNS:"
    say ""
    local entries=("this tree|cpu|$BIN")
    [ -n "$AGAINST" ] && entries+=("against|cpu|$AGAINST")
    warm_table cpu "${entries[@]}"
  fi
}

# Peak GPU memory while a command runs, sampled once a second.
with_gpu_peak() { # <label> <command…>
  local label=$1 samples="$OUT/gpu-samples.csv"; shift
  : >"$samples"
  (while :; do
    nvidia-smi --query-gpu=memory.used,utilization.gpu --format=csv,noheader,nounits >>"$samples" 2>/dev/null
    sleep 1
  done) &
  local sampler=$!
  "$@"
  local rc=$?
  kill "$sampler" 2>/dev/null; wait "$sampler" 2>/dev/null
  say "$(awk -F', *' -v l="$label" '$1 > m {m = $1} $2 > u {u = $2} END {printf "      %s: peak GPU memory %d MiB, peak utilization %d %%", l, m, u}' "$samples")"
  return "$rc"
}

section_cuda() {
  say "## CUDA (\`--features cuda\` build)"
  say ""
  command -v nvidia-smi >/dev/null 2>&1 || {
    say "nvidia-smi not found: no NVIDIA driver on this machine, the CUDA section is skipped."
    return 1
  }
  build cuda || {
    say "the cuda build failed — see build-cuda.log (docs/MODELS.md \"GPU execution providers\": glibc and ONNX Runtime notes)"
    return 1
  }
  # The proof that this binary converts on the GPU: with timing on it names
  # the providers it registered. A build without the feature, or a host
  # without usable CUDA libraries, would otherwise be timed as a GPU.
  local probe="$OUT/cuda-preflight.log"
  DOCLING_RS_EP=cuda DOCLING_RS_TIMING=1 "$BIN" tests/data/pdf/sources/code_and_formula.pdf >/dev/null 2>"$probe"
  if ! grep -ai 'execution providers' "$probe" | grep -qi cuda; then
    say "**CUDA did not start** — the binary did not report the CUDA provider; nothing below would be a GPU number."
    say '```'
    grep -av ' ms ' "$probe" | tail -15 | tee -a "$REPORT"
    say '```'
    say "(cuDNN / CUDA runtime libraries on the loader path? docs/MODELS.md; under WSL2: docs/WINDOWS.md)"
    return 1
  fi
  say "- preflight: $(grep -ai 'execution providers' "$probe" | head -1 | sed 's/^docling-rs: //')"
  say ""
  if [ "$DO_PERF" = 1 ]; then
    say "### Performance"
    say ""
    say "Whole process per PDF, cpu and cuda on this build, with the outputs compared (\`gpu_benchmark.sh\`):"
    say ""
    local only=$ONLY
    # (gpu_benchmark.sh matches the file name, extension included.)
    [ "$QUICK" = 1 ] && only='^(amt_handbook_sample|code_and_formula|multi_page)\.pdf$'
    with_gpu_peak "gpu_benchmark.sh" \
      step "cpu vs cuda, every corpus PDF" gpu-benchmark.log \
      env DOCLING_RS_BENCH_ONLY="$only" bash scripts/test/gpu_benchmark.sh "$RUNS"
    [ -f bench-gpu/report.md ] && cp bench-gpu/report.md "$OUT/gpu-benchmark-report.md" && cp bench-gpu/results.csv "$OUT/gpu-benchmark.csv"
    quote gpu-benchmark.log 'Corpus total'
    say '      (per-file table: `gpu-benchmark-report.md`)'
    say ""
    say "Warm conversion (pipeline loaded once), best and median of $ROUNDS rounds of $RUNS:"
    say ""
    # In `all` mode the default build's binary is timed in the same rounds:
    # what a user without the feature runs (int8 layout, the CPU runtime),
    # under the same load and temperature as the two columns beside it. The
    # last column is the first entry over cuda.
    local entries=("cuda build, cpu|cpu|$BIN" "cuda|cuda|$BIN")
    [ -x "$DEFAULT_BIN" ] && entries=("default build|cpu|$DEFAULT_BIN" "${entries[@]}")
    [ -n "$AGAINST" ] && entries=("against (cuda)|cuda|$AGAINST" "cuda|cuda|$BIN")
    warm_table cuda "${entries[@]}"
    if [ "$PYTHON" = 1 ]; then
      say "Against Python docling on CUDA (\`DOCLING_DEVICE=cuda\`, \`DOCLING_RS_EP=cuda\`), $RUNS runs:"
      say ""
      DOCLING_DEVICE=cuda DOCLING_RS_EP=cuda versus_python cuda "${GPU_FIXTURES[@]}"
    fi
  fi
  if [ "$DO_CONF" = 1 ]; then
    say "### Conformance under CUDA (reports — the baselines are the CPU's)"
    say ""
    export DOCLING_RS_EP=cuda
    conformance_pdf cuda
    unset DOCLING_RS_EP
    say ""
  fi
}

header
if ! assets_ready; then
  say ""
  say "Nothing left to run without those assets."
  exit 1
fi
case "$MODE" in
  cpu) section_cpu ;;
  cuda) section_cuda ;;
  all) section_cpu; section_cuda ;;
esac
# Leave the tree on the default build, whatever ran last.
if [ "$MODE" != cpu ]; then
  export DOCLING_RS_BUILD_FEATURES=""
  note "relinking the default build"
  build_rust_release >/dev/null 2>&1 || true
fi
echo
echo "report: $REPORT · logs beside it in $OUT/"
