#!/usr/bin/env bash
# Standalone prerelease fuzzing entrypoint for docling.rs.
# Bash 3.2 compatible (macOS and Linux); requires only rustup (+nightly) and
# cargo-fuzz (no Python/uv dependencies).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
FUZZ_DIR="${REPO_ROOT}/fuzz"
DATA_DIR="${REPO_ROOT}/tests/data"
CORPUS_ROOT="${FUZZ_DIR}/corpus"
ARTIFACTS_ROOT="${FUZZ_DIR}/artifacts"
MAX_INPUT_BYTES=131072
TIMEOUT_SECS=30
RSS_LIMIT_MB=2048

ALL_TARGETS="pdf_text_layer pdf_render_and_heif ooxml_docx ooxml_pptx_xlsx legacy_ole2_binary odf_containers rtf_and_epub html_and_mhtml markdown_asciidoc_vtt_csv email_and_zip_archive core_json_doctags_chunker image_decode_and_resize hf_tokenizer_chunker"

SECONDS_PER_TARGET=30
TARGETS_ARG=""
LIST_ONLY=0
BUILD_ONLY=0
JOBS=1
RUN_PROPTEST=1
PROPTEST_ONLY=0
DO_CMIN=0

usage() {
  cat <<EOF
Usage: $0 [options] [seconds]

Runs the standalone cargo-fuzz targets (default: ${SECONDS_PER_TARGET}s per target)
and the fuzz/ unit + proptest suites against default DOCLING_RS_* settings.

Options:
  --targets <csv>    Run only the listed fuzz targets (see --list)
  --list             Print available fuzz target names and exit
  --build-only       Build selected fuzz targets (and proptests) without running
  --jobs <N>         libFuzzer fork worker count (default: 1, stop on first crash)
  --timeout <secs>   Per-input libFuzzer timeout in seconds (default: ${TIMEOUT_SECS})
  --no-proptest      Skip cargo test --manifest-path fuzz/Cargo.toml --lib --tests
  --proptest-only    Run only the fuzz/ unit + proptest suites (no nightly needed)
  --cmin             Run cargo +nightly fuzz cmin on selected corpora after fuzzing
  -h, --help         Show this help

Environment:
  PROPTEST_CASES     Cases per property test (default: 128)
EOF
}

is_positive_int() {
  case "$1" in
    ''|*[!0-9]*) return 1 ;;
    0) return 1 ;;
    *) return 0 ;;
  esac
}

is_valid_target() {
  local needle="$1"
  local IFS=' '
  local t
  for t in $ALL_TARGETS; do
    if [ "$t" = "$needle" ]; then
      return 0
    fi
  done
  return 1
}

while [ $# -gt 0 ]; do
  case "$1" in
    --targets)
      if [ $# -lt 2 ]; then
        echo "error: --targets requires a comma-separated list" >&2
        exit 2
      fi
      TARGETS_ARG="$2"
      shift 2
      ;;
    --list)
      LIST_ONLY=1
      shift
      ;;
    --build-only)
      BUILD_ONLY=1
      shift
      ;;
    --jobs)
      if [ $# -lt 2 ] || ! is_positive_int "$2"; then
        echo "error: --jobs requires a positive integer" >&2
        exit 2
      fi
      JOBS="$2"
      shift 2
      ;;
    --timeout)
      if [ $# -lt 2 ] || ! is_positive_int "$2"; then
        echo "error: --timeout requires a positive integer" >&2
        exit 2
      fi
      TIMEOUT_SECS="$2"
      shift 2
      ;;
    --no-proptest)
      RUN_PROPTEST=0
      shift
      ;;
    --proptest-only)
      PROPTEST_ONLY=1
      RUN_PROPTEST=1
      shift
      ;;
    --cmin)
      DO_CMIN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      if [ $# -gt 0 ]; then
        SECONDS_PER_TARGET="$1"
        shift
      fi
      ;;
    -*)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if ! is_positive_int "$1"; then
        echo "error: seconds must be a positive integer, got: $1" >&2
        exit 2
      fi
      SECONDS_PER_TARGET="$1"
      shift
      ;;
  esac
done

if [ "$LIST_ONLY" -eq 1 ]; then
  for t in $ALL_TARGETS; do
    printf '%s\n' "$t"
  done
  exit 0
fi

SELECTED_TARGETS=""
if [ "$PROPTEST_ONLY" -eq 1 ]; then
  SELECTED_TARGETS=""
elif [ -n "$TARGETS_ARG" ]; then
  OLD_IFS="$IFS"
  IFS=','
  for tok in $TARGETS_ARG; do
    if [ -z "$tok" ]; then
      continue
    fi
    if ! is_valid_target "$tok"; then
      IFS="$OLD_IFS"
      echo "error: unknown target: ${tok} (run with --list)" >&2
      exit 2
    fi
    if [ -n "$SELECTED_TARGETS" ]; then
      SELECTED_TARGETS="${SELECTED_TARGETS} ${tok}"
    else
      SELECTED_TARGETS="$tok"
    fi
  done
  IFS="$OLD_IFS"
  if [ -z "$SELECTED_TARGETS" ]; then
    echo "error: --targets produced an empty selection" >&2
    exit 2
  fi
else
  SELECTED_TARGETS="$ALL_TARGETS"
fi

is_selected() {
  local needle="$1"
  local IFS=' '
  local t
  for t in $SELECTED_TARGETS; do
    if [ "$t" = "$needle" ]; then
      return 0
    fi
  done
  return 1
}

# Unset all DOCLING_RS_* variables so OnceLock config stays at defaults.
unset_docling_rs_env() {
  local var
  for var in $(env | awk -F= '/^DOCLING_RS_/ {print $1}'); do
    unset "$var"
  done
}

find_llvm_symbolizer() {
  local cand
  for cand in /opt/homebrew/opt/llvm/bin/llvm-symbolizer /usr/local/opt/llvm/bin/llvm-symbolizer; do
    if [ -x "$cand" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  if command -v llvm-symbolizer >/dev/null 2>&1; then
    command -v llvm-symbolizer
    return 0
  fi
  local sysroot found=""
  sysroot="$(rustc +nightly --print sysroot 2>/dev/null || true)"
  if [ -n "$sysroot" ] && [ -d "${sysroot}/lib/rustlib" ]; then
    found="$(find "${sysroot}/lib/rustlib" -type f -name "llvm-symbolizer" 2>/dev/null | head -n 1 || true)"
    if [ -n "$found" ] && [ -x "$found" ]; then
      printf '%s\n' "$found"
      return 0
    fi
  fi
  return 1
}

setup_asan_env() {
  local os
  os="$(uname -s)"
  case "$os" in
    Darwin)
      local sym=""
      if sym="$(find_llvm_symbolizer 2>/dev/null || true)" && [ -n "$sym" ]; then
        export ASAN_SYMBOLIZER_PATH="$sym"
      fi
      if [ "$JOBS" -gt 1 ]; then
        # Avoid macOS atos deadlocks inside forked workers.
        export ASAN_OPTIONS="detect_leaks=0:abort_on_error=1:symbolize=0"
      else
        export ASAN_OPTIONS="detect_leaks=0:abort_on_error=1"
      fi
      ;;
    *)
      export ASAN_OPTIONS="detect_leaks=0:abort_on_error=1:symbolize=1"
      ;;
  esac
}

check_nightly_and_cargo_fuzz() {
  if ! command -v rustup >/dev/null 2>&1; then
    echo "error: rustup not found. Install Rust via https://rustup.rs" >&2
    exit 1
  fi
  if ! rustup toolchain list | awk '{print $1}' | grep -q '^nightly'; then
    echo "error: nightly toolchain is not installed." >&2
    echo "       Run: rustup toolchain install nightly" >&2
    exit 1
  fi
  if ! cargo +nightly fuzz --version >/dev/null 2>&1; then
    echo "error: cargo-fuzz is not installed." >&2
    echo "       Run: cargo install cargo-fuzz" >&2
    exit 1
  fi
}

file_size_bytes() {
  local path="$1"
  local sz=""
  sz="$(stat -f%z "$path" 2>/dev/null || stat -c%s "$path" 2>/dev/null || echo "")"
  printf '%s' "$sz"
}

lower_ext() {
  local name="$1"
  case "$name" in
    *.*) printf '%s' "${name##*.}" | tr '[:upper:]' '[:lower:]' ;;
    *) printf '' ;;
  esac
}

ext_matches() {
  local ext="$1"
  local allowed="$2"
  if [ "$allowed" = "*" ]; then
    return 0
  fi
  local IFS=' '
  local a
  for a in $allowed; do
    if [ "$a" = "$ext" ]; then
      return 0
    fi
  done
  return 1
}

# copy_fixtures <fmt_dir> <target> <octal_selector_or_dash> <space_exts_or_star>
copy_fixtures() {
  local fmt_dir="$1"
  local target="$2"
  local selector="$3"
  local allowed_exts="$4"

  is_selected "$target" || return 0

  local src_dir="${DATA_DIR}/${fmt_dir}/sources"
  if [ ! -d "$src_dir" ]; then
    src_dir="${DATA_DIR}/${fmt_dir}"
  fi
  [ -d "$src_dir" ] || return 0

  local dst_dir="${CORPUS_ROOT}/${target}/seed_sync"
  mkdir -p "$dst_dir"

  local prefix_len=0
  if [ "$selector" != "-" ]; then
    prefix_len=1
  fi

  local item base ext sz dst
  for item in "$src_dir"/*; do
    [ -f "$item" ] || continue
    base="$(basename "$item")"
    ext="$(lower_ext "$base")"
    ext_matches "$ext" "$allowed_exts" || continue
    sz="$(file_size_bytes "$item")"
    case "$sz" in
      ''|*[!0-9]*) continue ;;
    esac
    if [ "$sz" -eq 0 ] || [ $((sz + prefix_len)) -gt "$MAX_INPUT_BYTES" ]; then
      continue
    fi
    if [ "$selector" = "-" ]; then
      cp "$item" "${dst_dir}/${base}"
    else
      dst="${dst_dir}/s${selector}_${base}"
      {
        printf "\\00${selector}"
        cat "$item"
      } > "$dst"
    fi
  done
}

seed_target_corpus() {
  local target="$1"
  local corpus_dir="${CORPUS_ROOT}/${target}"
  local curated_dir="${FUZZ_DIR}/seeds/${target}"
  mkdir -p "$corpus_dir"

  # 1. Copy curated seeds without overwriting mutated corpus files.
  if [ -d "$curated_dir" ]; then
    local item base dst
    for item in "$curated_dir"/*; do
      [ -f "$item" ] || continue
      base="$(basename "$item")"
      case "$base" in
        .*) continue ;;
      esac
      dst="${corpus_dir}/curated_${base}"
      if [ ! -f "$dst" ]; then
        cp "$item" "$dst"
      fi
    done
  fi

  # 2. Reset seed_sync/ so removed upstream fixtures do not linger.
  rm -rf "${corpus_dir}/seed_sync"
}

seed_all_selected_corpora() {
  [ -n "$SELECTED_TARGETS" ] || return 0
  local t
  for t in $SELECTED_TARGETS; do
    seed_target_corpus "$t"
  done

  [ -d "$DATA_DIR" ] || return 0

  # Matches verified tests/data/<fmt>/sources/ layout and target selector bytes.
  copy_fixtures "pdf" "pdf_text_layer" "-" "pdf"
  copy_fixtures "pdf" "pdf_render_and_heif" "0" "pdf"
  copy_fixtures "pdf" "pdf_render_and_heif" "2" "pdf"
  copy_fixtures "pdf_password" "pdf_text_layer" "-" "pdf"
  copy_fixtures "heif" "pdf_render_and_heif" "1" "heic"
  copy_fixtures "heif" "image_decode_and_resize" "-" "heic"
  copy_fixtures "scanned" "image_decode_and_resize" "-" "png jpg jpeg tif tiff webp gif bmp"
  copy_fixtures "webp" "image_decode_and_resize" "-" "webp"
  copy_fixtures "tiff" "image_decode_and_resize" "-" "tif tiff"
  copy_fixtures "docx" "ooxml_docx" "-" "docx docm"
  copy_fixtures "pptx" "ooxml_pptx_xlsx" "0" "pptx pptm"
  copy_fixtures "xlsx" "ooxml_pptx_xlsx" "1" "xlsx xlsm"
  copy_fixtures "doc" "legacy_ole2_binary" "0" "doc"
  copy_fixtures "ppt" "legacy_ole2_binary" "1" "ppt"
  copy_fixtures "xls" "legacy_ole2_binary" "2" "xls"
  copy_fixtures "odf" "odf_containers" "0" "odt"
  copy_fixtures "odf" "odf_containers" "1" "ods"
  copy_fixtures "odf" "odf_containers" "2" "odp"
  copy_fixtures "rtf" "rtf_and_epub" "0" "rtf"
  copy_fixtures "epub" "rtf_and_epub" "1" "epub"
  copy_fixtures "html" "html_and_mhtml" "0" "html htm xhtml"
  copy_fixtures "mhtml" "html_and_mhtml" "1" "mhtml mht"
  copy_fixtures "md" "markdown_asciidoc_vtt_csv" "0" "md markdown"
  copy_fixtures "md" "hf_tokenizer_chunker" "0" "md markdown"
  copy_fixtures "asciidoc" "markdown_asciidoc_vtt_csv" "1" "adoc asciidoc"
  copy_fixtures "webvtt" "markdown_asciidoc_vtt_csv" "2" "vtt"
  copy_fixtures "csv" "markdown_asciidoc_vtt_csv" "3" "csv"
  copy_fixtures "email" "email_and_zip_archive" "0" "eml"
  copy_fixtures "email" "legacy_ole2_binary" "3" "msg"
  copy_fixtures "doclang" "core_json_doctags_chunker" "2" "dclg xml doclang"
  copy_fixtures "doclang" "core_json_doctags_chunker" "3" "dclx"
}

sync_fuzz_lockfile() {
  local root_lock="${REPO_ROOT}/Cargo.lock"
  local fuzz_lock="${FUZZ_DIR}/Cargo.lock"
  local stamp="${FUZZ_DIR}/target/.seeded_root_cargo.lock"
  [ -f "$root_lock" ] || return 0
  mkdir -p "${FUZZ_DIR}/target"
  if [ ! -f "$fuzz_lock" ] || [ ! -f "$stamp" ] || ! cmp -s "$root_lock" "$stamp"; then
    cp "$root_lock" "$fuzz_lock"
    cp "$root_lock" "$stamp"
    printf '[run_all] Seeded fuzz/Cargo.lock from root Cargo.lock\n'
  fi
}

find_target_bin() {
  local target="$1"
  local host="" cand=""
  host="$(rustc +nightly -vV 2>/dev/null | awk '/^host:/ {print $2}' || true)"
  if [ -n "$host" ]; then
    cand="${FUZZ_DIR}/target/${host}/release/${target}"
    if [ -x "$cand" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
  fi
  cand="$(find "${FUZZ_DIR}/target" -path "*/release/${target}" -type f -perm -111 2>/dev/null | head -n 1 || true)"
  if [ -n "$cand" ] && [ -x "$cand" ]; then
    printf '%s\n' "$cand"
    return 0
  fi
  return 1
}

prune_slow_synced_seeds() {
  local target="$1"
  local corpus_dir="$2"
  local log_file="$3"
  local sync_dir="${corpus_dir}/seed_sync"
  [ -d "$sync_dir" ] || return 0

  local count=0 f
  for f in "$sync_dir"/*; do
    [ -f "$f" ] || continue
    count=$((count + 1))
  done
  [ "$count" -gt 0 ] || return 0

  local target_bin=""
  if ! target_bin="$(find_target_bin "$target")"; then
    return 0
  fi

  local seed_timeout=5
  if [ "$TIMEOUT_SECS" -lt 5 ]; then
    seed_timeout="$TIMEOUT_SECS"
  fi

  local dry_art="${RUN_LOG_DIR}/seed_check/${target}"
  local iter=0 rc=0 af="" matched=0
  while [ "$iter" -lt "$count" ]; do
    iter=$((iter + 1))
    rm -rf "$dry_art"
    mkdir -p "$dry_art"

    set +e
    "$target_bin" \
      -runs=0 \
      -timeout="$seed_timeout" \
      -rss_limit_mb="$RSS_LIMIT_MB" \
      -artifact_prefix="${dry_art}/" \
      "$sync_dir" >> "$log_file" 2>&1
    rc=$?
    set -e

    if [ "$rc" -eq 0 ]; then
      rm -rf "$dry_art"
      return 0
    fi

    # Never drop a synced seed that triggers a real crash, OOM, or leak.
    for af in "$dry_art"/crash-* "$dry_art"/oom-* "$dry_art"/leak-*; do
      if [ -f "$af" ]; then
        rm -rf "$dry_art"
        return 0
      fi
    done

    matched=0
    for af in "$dry_art"/timeout-*; do
      [ -f "$af" ] || continue
      for f in "$sync_dir"/*; do
        [ -f "$f" ] || continue
        if cmp -s "$af" "$f"; then
          printf '[run_all] Skipping slow synced seed %s/%s (> %ss under ASan)\n' \
            "$target" "$(basename "$f")" "$seed_timeout"
          rm -f "$f"
          matched=1
          break
        fi
      done
    done

    rm -rf "$dry_art"
    if [ "$matched" -eq 0 ]; then
      return 0
    fi
  done
}

build_merged_dict() {
  local target="$1"
  local out_path="$2"
  local dict_dir="${FUZZ_DIR}/dictionaries"
  local dicts=""

  case "$target" in
    pdf_text_layer|pdf_render_and_heif)
      dicts="pdf.dict utf8_hostile.dict"
      ;;
    ooxml_docx|ooxml_pptx_xlsx|odf_containers|core_json_doctags_chunker)
      dicts="xml_ooxml.dict utf8_hostile.dict"
      ;;
    html_and_mhtml|email_and_zip_archive)
      dicts="html_mhtml.dict utf8_hostile.dict"
      ;;
    rtf_and_epub)
      dicts="rtf.dict html_mhtml.dict utf8_hostile.dict"
      ;;
    markdown_asciidoc_vtt_csv|hf_tokenizer_chunker)
      dicts="markdown.dict utf8_hostile.dict"
      ;;
    image_decode_and_resize)
      dicts="image.dict utf8_hostile.dict"
      ;;
    *)
      dicts="utf8_hostile.dict"
      ;;
  esac

  : > "$out_path"
  local d p count=0
  for d in $dicts; do
    p="${dict_dir}/${d}"
    if [ -f "$p" ]; then
      cat "$p" >> "$out_path"
      printf '\n' >> "$out_path"
      count=$((count + 1))
    fi
  done

  if [ "$count" -gt 0 ] && [ -s "$out_path" ]; then
    return 0
  fi
  rm -f "$out_path"
  return 1
}

parse_libfuzzer_stat() {
  local log_file="$1"
  local kind="$2"
  awk -v kind="$kind" '
    kind == "execs" && /stat::number_of_executed_units:/ { val = $NF }
    kind == "eps"   && /stat::average_exec_per_sec:/     { val = $NF }
    kind == "cov"   && match($0, /cov: [0-9]+/) {
      s = substr($0, RSTART + 5, RLENGTH - 5)
      val = s
    }
    kind == "ft"    && match($0, /ft: [0-9]+/) {
      s = substr($0, RSTART + 4, RLENGTH - 4)
      val = s
    }
    END {
      if (val == "") print "-"
      else print val
    }
  ' "$log_file"
}

unset_docling_rs_env
export PROPTEST_DISABLE_FAILURE_PERSISTENCE=1
export PROPTEST_CASES="${PROPTEST_CASES:-128}"

if [ -n "$SELECTED_TARGETS" ]; then
  check_nightly_and_cargo_fuzz
  setup_asan_env
fi

RUN_ID="$(date -u +%Y%m%d-%H%M%S)"
RUN_LOG_DIR="${FUZZ_DIR}/logs/${RUN_ID}"
RUN_ART_DIR="${RUN_LOG_DIR}/artifacts"
RESULTS_TSV="${RUN_LOG_DIR}/results.tsv"
FINDINGS_TSV="${RUN_LOG_DIR}/findings.tsv"
mkdir -p "$RUN_LOG_DIR" "$RUN_ART_DIR"
: > "$RESULTS_TSV"
: > "$FINDINGS_TSV"

record_row() {
  # name, status, execs, eps, cov, artifacts, note
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" "$5" "$6" "$7" >> "$RESULTS_TSV"
}

OVERALL_FAILED=0

sync_fuzz_lockfile

# 1. Unit + proptest suites in fuzz/
if [ "$RUN_PROPTEST" -eq 1 ]; then
  pt_log="${RUN_LOG_DIR}/proptest.log"
  if [ "$BUILD_ONLY" -eq 1 ]; then
    printf '[run_all] Building fuzz unit + proptest suites...\n'
    if cargo test --manifest-path "${FUZZ_DIR}/Cargo.toml" --lib --tests --release --no-run > "$pt_log" 2>&1; then
      record_row "fuzz_tests(proptest)" "BUILT" "-" "-" "-" "0" "no-run"
    else
      record_row "fuzz_tests(proptest)" "BUILD_FAIL" "-" "-" "-" "0" "$pt_log"
      OVERALL_FAILED=1
    fi
  else
    printf '[run_all] Running fuzz unit + proptest suites (PROPTEST_CASES=%s)...\n' "$PROPTEST_CASES"
    if cargo test --manifest-path "${FUZZ_DIR}/Cargo.toml" --lib --tests --release > "$pt_log" 2>&1; then
      record_row "fuzz_tests(proptest)" "PASS" "-" "-" "-" "0" "cases=${PROPTEST_CASES}"
    else
      record_row "fuzz_tests(proptest)" "FAIL" "-" "-" "-" "0" "$pt_log"
      OVERALL_FAILED=1
    fi
  fi
fi

# 2. Seed corpora for selected cargo-fuzz targets
if [ -n "$SELECTED_TARGETS" ] && [ "$BUILD_ONLY" -eq 0 ]; then
  printf '[run_all] Seeding local corpora under fuzz/corpus/...\n'
  seed_all_selected_corpora
fi

# 3. Build and run selected cargo-fuzz targets
for target in $SELECTED_TARGETS; do
  t_log="${RUN_LOG_DIR}/${target}.log"
  t_corpus="${CORPUS_ROOT}/${target}"
  t_run_art="${RUN_ART_DIR}/${target}"
  t_dst_art="${ARTIFACTS_ROOT}/${target}"
  mkdir -p "$t_corpus" "$t_run_art" "$t_dst_art"

  printf '[run_all] Building %s...\n' "$target"
  if ! cargo +nightly fuzz build --fuzz-dir "$FUZZ_DIR" "$target" --sanitizer address --release > "$t_log" 2>&1; then
    record_row "$target" "BUILD_FAIL" "-" "-" "-" "0" "$t_log"
    OVERALL_FAILED=1
    continue
  fi

  if [ "$BUILD_ONLY" -eq 1 ]; then
    record_row "$target" "BUILT" "-" "-" "-" "0" "-"
    continue
  fi

  prune_slow_synced_seeds "$target" "$t_corpus" "$t_log"

  merged_dict="${RUN_LOG_DIR}/${target}.merged.dict"
  dict_flag=""
  if build_merged_dict "$target" "$merged_dict"; then
    dict_flag="-dict=${merged_dict}"
  fi

  fork_flags=""
  if [ "$JOBS" -gt 1 ]; then
    fork_flags="-fork=${JOBS} -ignore_crashes=1 -ignore_timeouts=1 -ignore_ooms=1"
  fi

  printf '[run_all] Fuzzing %s (%ss, jobs=%s, timeout=%ss)...\n' "$target" "$SECONDS_PER_TARGET" "$JOBS" "$TIMEOUT_SECS"
  set +e
  # shellcheck disable=SC2086
  cargo +nightly fuzz run --fuzz-dir "$FUZZ_DIR" "$target" "$t_corpus" --sanitizer address --release -- \
    $dict_flag \
    $fork_flags \
    -timeout="$TIMEOUT_SECS" \
    -rss_limit_mb="$RSS_LIMIT_MB" \
    -max_len="$MAX_INPUT_BYTES" \
    -max_total_time="$SECONDS_PER_TARGET" \
    -artifact_prefix="${t_run_art}/" \
    -print_final_stats=1 >> "$t_log" 2>&1
  rc=$?
  set -e

  execs="$(parse_libfuzzer_stat "$t_log" execs)"
  eps="$(parse_libfuzzer_stat "$t_log" eps)"
  cov="$(parse_libfuzzer_stat "$t_log" cov)"

  art_count=0
  for af in "$t_run_art"/crash-* "$t_run_art"/timeout-* "$t_run_art"/oom-* "$t_run_art"/leak-*; do
    [ -f "$af" ] || continue
    base="$(basename "$af")"
    dest="${t_dst_art}/${base}"
    mv "$af" "$dest"
    printf '%s\t%s\n' "$target" "$dest" >> "$FINDINGS_TSV"
    art_count=$((art_count + 1))
  done

  if [ "$art_count" -gt 0 ]; then
    record_row "$target" "CRASH" "$execs" "$eps" "$cov" "$art_count" "$t_log"
    OVERALL_FAILED=1
  elif [ "$rc" -ne 0 ]; then
    record_row "$target" "FAIL" "$execs" "$eps" "$cov" "0" "rc=${rc} ${t_log}"
    OVERALL_FAILED=1
  else
    record_row "$target" "PASS" "$execs" "$eps" "$cov" "0" "-"
  fi

  if [ "$DO_CMIN" -eq 1 ]; then
    cmin_log="${RUN_LOG_DIR}/${target}.cmin.log"
    printf '[run_all] Minimizing corpus for %s...\n' "$target"
    if ! cargo +nightly fuzz cmin --fuzz-dir "$FUZZ_DIR" "$target" "$t_corpus" --sanitizer address --release -- \
        -timeout="$TIMEOUT_SECS" -rss_limit_mb="$RSS_LIMIT_MB" > "$cmin_log" 2>&1; then
      printf '[run_all] warning: cmin failed for %s (see %s)\n' "$target" "$cmin_log" >&2
      OVERALL_FAILED=1
    fi
  fi
done

printf '\n'
printf '%-28s %-10s %10s %8s %8s %5s  %s\n' "TARGET" "STATUS" "EXECS" "EXEC/S" "COV" "ARTS" "LOG/NOTE"
printf '%-28s %-10s %10s %8s %8s %5s  %s\n' "------" "------" "-----" "------" "---" "----" "--------"
while IFS=$'\t' read -r name status execs eps cov arts note; do
  [ -n "$name" ] || continue
  printf '%-28s %-10s %10s %8s %8s %5s  %s\n' "$name" "$status" "$execs" "$eps" "$cov" "$arts" "$note"
done < "$RESULTS_TSV"

if [ -s "$FINDINGS_TSV" ]; then
  printf '\nNew artifacts found — reproduce, minimize, and distill into regression tests:\n'
  while IFS=$'\t' read -r target art_path; do
    [ -n "$target" ] || continue
    rel_art="${art_path#"${REPO_ROOT}/"}"
    printf '\n  [%s] %s\n' "$target" "$rel_art"
    printf '    Repro:    cargo +nightly fuzz run --fuzz-dir fuzz %s --sanitizer address --release %s\n' "$target" "$rel_art"
    printf '    Minimize: cargo +nightly fuzz tmin --fuzz-dir fuzz %s --sanitizer address --release %s\n' "$target" "$rel_art"
  done < "$FINDINGS_TSV"
fi

printf '\nLogs saved to: %s\n' "${RUN_LOG_DIR#"${REPO_ROOT}/"}"

if [ "$OVERALL_FAILED" -ne 0 ]; then
  exit 1
fi
exit 0
