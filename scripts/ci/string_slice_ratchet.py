#!/usr/bin/env python3
"""A ratchet on `clippy::string_slice` for docling-core and docling (#1441).

The UTF-8 slice panics (#1421: `[a](é:/)`, SYLK `C;é`, MHTML `start="é日"`,
`%日a`, `<a:srgbClr val="aéaaa"/>`) are one bug class: a `&s[a..b]` /
`split_at(n)` whose byte offset is not a character boundary. The mutation
pass (`crates/docling/tests/suite/utf8_mutation.rs`) finds the ones a
fixture reaches; this finds the sites. `clippy::string_slice` is a
restriction lint that flags every index-slice of a `str` — most of the
existing ones are fine (the offset came from `find` of an ASCII pattern),
so it cannot be denied outright. Instead its warnings are counted per file
and held to the committed baseline, `scripts/ci/string_slice_baseline.tsv`
— the shape of `tests/snapshots/pdf_groundtruth.tsv`:

- a file whose count **rises** fails: each new slice needs a look —
  `s.get(a..b)`, `chars()`, `as_bytes()`, or, when the offset is known to
  be a boundary, a raised baseline with the reason in the line's comment;
- a file whose count **drops** fails too, so the baseline follows the code
  down and a fixed site cannot quietly come back;
- `--write` records the current counts (comments of the lines kept).

Only the library targets with their default features are linted: tests,
examples and code behind other features slice their own fixtures.

    scripts/ci/string_slice_ratchet.py               # check (CI: the lint job)
    scripts/ci/string_slice_ratchet.py --write       # record a move
    scripts/ci/string_slice_ratchet.py --toolchain 1.96.0   # CI's clippy locally

The counts are clippy's, so take them with CI's pinned toolchain
(`LINT_TOOLCHAIN` in ci.yml): another clippy may see a few more or fewer.
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import subprocess
import sys

ROOT = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))
BASELINE = os.path.join(ROOT, "scripts", "ci", "string_slice_baseline.tsv")
# The crates held, by their source directory (cargo also lints the other
# workspace members it checks on the way — docling-pdf, docling-asr — and
# those are not counted).
CRATES = {"docling-core": "crates/docling-core/", "docling": "crates/docling/"}
LINT = "clippy::string_slice"


def clippy_messages(toolchain: str | None) -> list[str]:
    cargo = ["cargo"] + ([f"+{toolchain}"] if toolchain else [])
    packages = [arg for name in CRATES for arg in ("-p", name)]
    cmd = cargo + ["clippy", *packages, "--lib", "--message-format=json", "--", "-W", LINT]
    print("+", " ".join(cmd), file=sys.stderr, flush=True)
    proc = subprocess.run(cmd, cwd=ROOT, stdout=subprocess.PIPE, text=True)
    if proc.returncode != 0:
        sys.exit(f"cargo clippy failed (exit {proc.returncode})")
    return proc.stdout.splitlines()


def count(lines: list[str]) -> collections.Counter[str]:
    counts: collections.Counter[str] = collections.Counter()
    seen = set()
    for line in lines:
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        if msg.get("reason") != "compiler-message":
            continue
        diag = msg["message"]
        if (diag.get("code") or {}).get("code") != LINT:
            continue
        span = next((s for s in diag["spans"] if s.get("is_primary")), None)
        if span is None:
            continue
        path = span["file_name"].replace("\\", "/")
        if os.path.isabs(path):
            path = os.path.relpath(path, ROOT).replace("\\", "/")
        if not any(path.startswith(prefix) for prefix in CRATES.values()):
            continue
        # A macro expanded twice reports one site twice: count sites.
        site = (path, span["line_start"], span["column_start"])
        if site in seen:
            continue
        seen.add(site)
        counts[path] += 1
    return counts


def read_baseline() -> tuple[dict[str, int], dict[str, str]]:
    counts: dict[str, int] = {}
    comments: dict[str, str] = {}
    if not os.path.exists(BASELINE):
        return counts, comments
    with open(BASELINE, encoding="utf-8") as fh:
        for raw in fh:
            line = raw.rstrip("\n")
            if not line.strip() or line.startswith("#"):
                continue
            fields = line.split("\t")
            if len(fields) < 2 or not fields[1].strip().isdigit():
                sys.exit(f"{BASELINE}: not `path<TAB>count[<TAB># reason]`: {line!r}")
            counts[fields[0]] = int(fields[1])
            if len(fields) > 2:
                comments[fields[0]] = "\t".join(fields[2:])
    return counts, comments


def write_baseline(counts: collections.Counter[str], comments: dict[str, str]) -> None:
    with open(BASELINE, "w", encoding="utf-8", newline="\n") as fh:
        fh.write(
            "# clippy::string_slice warnings per file, docling-core + docling --lib (#1441).\n"
            "# Checked by scripts/ci/string_slice_ratchet.py in CI's lint job; a count may\n"
            "# not move in either direction without this file. Record a move with --write;\n"
            "# a raised count keeps its reason in a third, `# …` column.\n"
            f"# total\t{sum(counts.values())}\n"
        )
        for path in sorted(counts):
            line = f"{path}\t{counts[path]}"
            if path in comments:
                line += "\t" + comments[path]
            fh.write(line + "\n")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--write", action="store_true", help="record the current counts")
    parser.add_argument("--toolchain", help="run `cargo +TOOLCHAIN clippy`")
    parser.add_argument(
        "--from-json",
        metavar="FILE",
        help="read `cargo clippy --message-format=json` output from FILE instead of running it",
    )
    args = parser.parse_args()

    if args.from_json:
        with open(args.from_json, encoding="utf-8") as fh:
            lines = fh.read().splitlines()
    else:
        lines = clippy_messages(args.toolchain)
    current = count(lines)
    if not current:
        # Every crate has some: none means the lint did not run (a clippy
        # without it, or a cargo that printed no diagnostics).
        sys.exit(f"no {LINT} warnings at all — did the lint run?")

    baseline, comments = read_baseline()
    if args.write:
        write_baseline(current, comments)
        print(f"wrote {os.path.relpath(BASELINE, ROOT)}: {sum(current.values())} sites in {len(current)} files")
        return 0

    rose, fell = [], []
    for path in sorted(set(current) | set(baseline)):
        now, was = current.get(path, 0), baseline.get(path, 0)
        if now > was:
            rose.append((path, was, now))
        elif now < was:
            fell.append((path, was, now))
    gha = os.environ.get("GITHUB_ACTIONS") == "true"
    for path, was, now in rose:
        text = f"{path}: {LINT} {was} -> {now}: a new str slice — use .get(a..b) / chars() / as_bytes(), or raise the baseline with a reason"
        print(f"::error file={path}::{text}" if gha else f"ROSE  {text}")
    for path, was, now in fell:
        text = f"{path}: {LINT} {was} -> {now}: fewer slices — lower the baseline (--write)"
        print(f"::error file={path}::{text}" if gha else f"FELL  {text}")
    total_now, total_was = sum(current.values()), sum(baseline.values())
    if rose or fell:
        print(
            f"{LINT}: {total_was} -> {total_now} sites; "
            f"{len(rose)} file(s) rose, {len(fell)} fell. "
            "Record an intended move with scripts/ci/string_slice_ratchet.py --write."
        )
        return 1
    print(f"{LINT}: {total_now} sites in {len(current)} files, as the baseline says")
    return 0


if __name__ == "__main__":
    sys.exit(main())
