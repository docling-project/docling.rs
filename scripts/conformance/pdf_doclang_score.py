#!/usr/bin/env python3
"""Score the PDF DocLang of both writers against docling (#1454).

Input is the dump of the ignored measurement test, which converts every PDF
of the corpus once with the models and writes the nodes' writer's DocLang
(``<name>.nodes.dclg``) and the exported one (``<name>.dclg``, the tree
serializer's):

    cargo test --release -p docling --lib --no-run
    DOCLING_RS_RENDERER=docling-parse PDF_DOCLANG_DUMP=/tmp/pdfdump \
        target/release/deps/docling-<hash> --ignored --nocapture \
        pdf_doclang_from_nodes_and_as_exported        # from the repo root
    .venv-compare/bin/python scripts/conformance/pdf_doclang_score.py . /tmp/pdfdump

Two references, both scored as dclx_conformance.sh scores (dclx_diff.py at
+/-2 grid units, picture ``<src>`` lines left out — the dump has placeholders):

  archive      docling's committed ``groundtruth_dclx`` archive — whatever
               docling-core wrote when it was generated;
  core-of-gt   this venv's docling-core ``export_to_doclang()`` of docling's
               committed groundtruth JSON — today's serializer on docling's
               own document, so what is left is the pipeline, not the writer.
"""
import sys, os, glob, zipfile, re, subprocess, tempfile, warnings
warnings.simplefilter("ignore")
from docling_core.types.doc import DoclingDocument
root, dump = sys.argv[1], sys.argv[2]
DIFF = os.path.join(root, 'scripts/conformance/dclx_diff.py')
def norm(s):
    s = re.sub(r'(image_[0-9]{6})_[0-9a-f]+\.png', r'\1_NORM.png', s)
    s = re.sub(r'data:image/[a-z]+;base64,[A-Za-z0-9+/=]+', 'data:image/NORM', s)
    # the pictures: one writer run has placeholders, the archive has files
    s = re.sub(r'\n\s*<src uri="[^"]*"/>', '', s)
    s = re.sub(r'<doclang version="[^"]*">', '<doclang>', s)
    return s
def score(ref, ours, tol=2):
    with tempfile.TemporaryDirectory() as t:
        a, b = os.path.join(t, 'ref.xml'), os.path.join(t, 'ours.xml')
        open(a, 'w').write(norm(ref)); open(b, 'w').write(norm(ours))
        d = int(subprocess.run([sys.executable, DIFF, a, b, '--tol', str(tol)], capture_output=True, text=True).stdout.strip() or 0)
        lr, lo = norm(ref).count('\n') + 1, norm(ours).count('\n') + 1
        m = max(lr, lo, 1)
        return d, max(0, 100 * (m * 2 - d) // (m * 2))
tot = {k: [0, 0, 0] for k in ('arch.nodes', 'arch.tree', 'core.nodes', 'core.tree')}
print(f"{'fixture':30} {'archive: nodes':>16} {'tree':>12} {'core-of-gt: nodes':>18} {'tree':>12}")
for f in sorted(glob.glob(os.path.join(dump, '*.pdf.dclg'))):
    name = os.path.basename(f)[:-len('.dclg')]
    nodes = open(f[:-len('.dclg')] + '.nodes.dclg').read(); tree = open(f).read()
    row = [name[:30]]
    arch = os.path.join(root, 'tests/data/pdf/groundtruth_dclx', name + '.dclx')
    gt = os.path.join(root, 'tests/data/pdf/groundtruth', name[:-4] + '.json')
    refs = {}
    if os.path.exists(arch):
        refs['arch'] = zipfile.ZipFile(arch).read('document.xml').decode()
    if os.path.exists(gt):
        try: refs['core'] = DoclingDocument.model_validate_json(open(gt).read()).export_to_doclang()
        except Exception as e: pass
    for k in ('arch', 'core'):
        for w, text in (('nodes', nodes), ('tree', tree)):
            if k in refs:
                d, s = score(refs[k], text); t = tot[f'{k}.{w}']; t[0] += d; t[1] += s; t[2] += 1
                row.append(f"{d:>8} {s:>3}%")
            else: row.append(f"{'-':>12}")
    print(f"{row[0]:30} {row[1]:>16} {row[2]:>12} {row[3]:>18} {row[4]:>12}")
for k, (d, s, n) in tot.items():
    print(f"{k}: {n} files, {d} diff lines, avg {s // max(n,1)}%")
