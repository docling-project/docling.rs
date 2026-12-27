#!/usr/bin/env python3
"""Every `include_bytes!` / `include_str!` under a crate's `src/` must name a
file inside that crate.

A crate is built outside the repository too: `cargo publish` packages the crate
directory alone, and the Python wheels are built from maturin's sdist, which
carries the binding and its path dependencies and nothing of the repository's
root. A path that climbs out of the crate — to the shared fixtures in
`tests/data`, say — compiles in a checkout and fails there: v2.126.7's wheels
all stopped on `include_bytes!("../../../tests/data/pdf/sources/base14_fonts.pdf")`
in `docling-py`, after CI had passed.

Usage: scripts/ci/check_crate_includes.py      (exit 1 and one line per offence)
"""

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
# include_x!("path") — relative to the file — and
# include_x!(concat!(env!("CARGO_MANIFEST_DIR"), "/path")) — relative to the crate.
LITERAL = re.compile(r'include_(?:bytes|str)!\(\s*"([^"]+)"')
MANIFEST = re.compile(
    r'include_(?:bytes|str)!\(\s*concat!\(\s*env!\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*"([^"]+)"'
)


def main() -> int:
    bad = 0
    for manifest in sorted(ROOT.glob("crates/*/Cargo.toml")):
        crate = manifest.parent.resolve()
        for source in sorted((crate / "src").rglob("*.rs")):
            text = source.read_text(encoding="utf-8", errors="replace")
            found = [(m, source.parent / m.group(1)) for m in LITERAL.finditer(text)]
            found += [(m, crate / m.group(1).lstrip("/")) for m in MANIFEST.finditer(text)]
            for match, target in found:
                target = target.resolve()
                if crate == target or crate in target.parents:
                    continue
                line = text.count("\n", 0, match.start()) + 1
                where = source.relative_to(ROOT)
                print(
                    f"::error file={where},line={line}::{where}:{line}: include of "
                    f"{target.relative_to(ROOT) if ROOT in target.parents else target} reaches "
                    f"outside crates/{crate.name} — a packaged crate or an sdist does not carry "
                    f"it; keep the file inside the crate"
                )
                bad += 1
    if bad:
        return 1
    print("every include under crates/*/src stays inside its crate")
    return 0


if __name__ == "__main__":
    sys.exit(main())
