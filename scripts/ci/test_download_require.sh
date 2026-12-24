#!/usr/bin/env bash
# DOCLING_RS_MODELS_VERIFY=require in download_dependencies.sh fetches
# nothing it cannot check: a URL outside the release is not requested — a
# fallback mirror is passed over, an optional file skipped, an upstream-only
# model an error. Offline: the release is a directory served over file://,
# and every https request is sent to a dead proxy, so a fallback that *was*
# attempted shows as such.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SCRIPT="$ROOT/scripts/install/download_dependencies.sh"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
export https_proxy=http://127.0.0.1:9 HTTPS_PROXY=http://127.0.0.1:9

publish() { # <release-dir> <asset>... — the assets and their SHA256SUMS
  rel=$1; shift
  mkdir -p "$rel"
  for a in "$@"; do printf '%s\n' "$a" > "$rel/$a"; done
  (cd "$rel" && rm -f SHA256SUMS && sha256sum -- * > SHA256SUMS)
}
# What a default run asks the release for (minus the optional sidecars).
ASSETS="layout_heron.onnx ocr_rec.onnx ppocr_keys_v1.txt ocr_rec_en.onnx en_dict.txt
  ocr_det.onnx ocr_rec_v6.onnx ocr_rec_v6_dict.txt ocr_textline_ori.onnx
  encoder.onnx decoder.onnx bbox.onnx picture_classifier.onnx chunk_tokenizer.json
  asr_encoder_model.onnx asr_decoder_model.onnx asr_vocab.json"

run() { # <mode> <release-dir> <workdir> [flags] → stdout+stderr in $tmp/log, exit code returned
  mode=$1 rel=$2 work=$3; shift 3
  mkdir -p "$work"
  (cd "$work" && DOCLING_RS_MODELS_URL="file://$rel" DOCLING_RS_MODELS_VERIFY="$mode" \
    sh "$SCRIPT" "$@") > "$tmp/log" 2>&1
}
fail() { echo "FAIL: $1" >&2; sed 's/^/    /' "$tmp/log" >&2; exit 1; }

# 1. A release that hosts everything: the run completes from it alone, and
#    the one upstream-only optional file is passed over, by name.
# shellcheck disable=SC2086
publish "$tmp/full" $ASSETS
run require "$tmp/full" "$tmp/w1" || fail "a complete release did not install under require"
for f in layout_heron.onnx ocr_det.onnx tableformer/bbox.onnx asr/vocab.json chunk/tokenizer.json; do
  [ -f "$tmp/w1/.models/$f" ] || fail ".models/$f is missing"
done
grep -q 'added_tokens.json: skipped — https://huggingface.co/.* is not a release asset' "$tmp/log" \
  || fail "the upstream-only optional file was not reported as skipped"
grep -q 'trying the next mirror' "$tmp/log" && fail "an upstream mirror was tried under require"

# 2. A release without one mirrored model: an error, not the upstream host.
# shellcheck disable=SC2086
publish "$tmp/partial" $(echo $ASSETS | tr ' ' '\n' | grep -vx 'ocr_det.onnx')
if run require "$tmp/partial" "$tmp/w2"; then fail "a missing release asset was not fatal under require"; fi
grep -q 'ocr_det.onnx is not in the release .* does not fall back to an upstream host' "$tmp/log" \
  || fail "no 'does not fall back' error for the missing asset"
[ ! -e "$tmp/w2/.models/ocr_det.onnx" ] || fail "ocr_det.onnx landed anyway"

# 3. The same release under auto: the fallback *is* attempted (and fails
#    here, on the dead proxy).
if run auto "$tmp/partial" "$tmp/w3"; then fail "the dead proxy let a fallback through"; fi
grep -q 'trying the next mirror' "$tmp/log" || fail "auto did not try the upstream mirror"

# 4. A model that lives only upstream: an error naming it, before any request.
if run require "$tmp/full" "$tmp/w4" --asr-model=whisper_tiny_en; then
  fail "an upstream-only ASR preset installed under require"
fi
grep -q 'whisper_tiny_en/encoder_model.onnx: https://huggingface.co/.* is not a release asset' "$tmp/log" \
  || fail "no 'not a release asset' error for the upstream-only preset"

# 5. Hosted but not in the manifest stays fatal (an asset uploaded by hand).
# shellcheck disable=SC2086
publish "$tmp/unlisted" $ASSETS
echo extra > "$tmp/unlisted/layout_heron_int8.onnx"
if run require "$tmp/unlisted" "$tmp/w5"; then fail "an unlisted release asset was accepted under require"; fi
grep -q 'layout_heron_int8.onnx is not listed' "$tmp/log" || fail "no 'not listed' error"
echo "ok"
