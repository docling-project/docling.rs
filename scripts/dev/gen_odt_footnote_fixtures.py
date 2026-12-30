"""The ODT footnote fixture of #1600 (synthetic, ODF 1.3): one note with a
link, one of two paragraphs with a line break and a `text:s` space.

    python3 scripts/dev/gen_odt_footnote_fixtures.py crates/docling/tests/data/odf/sources
"""
import os
import sys
import zipfile

NS = (
    'xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
    'xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" '
    'xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" '
    'xmlns:xlink="http://www.w3.org/1999/xlink" '
)
MIME = "application/vnd.oasis.opendocument.text"


def write(path: str, body: str) -> None:
    content = (
        f'<?xml version="1.0" encoding="UTF-8"?><office:document-content {NS} office:version="1.3">'
        f"<office:body><office:text>{body}</office:text></office:body></office:document-content>"
    )
    manifest = (
        '<?xml version="1.0" encoding="UTF-8"?><manifest:manifest '
        'xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3">'
        f'<manifest:file-entry manifest:full-path="/" manifest:media-type="{MIME}"/>'
        '<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>'
        "</manifest:manifest>"
    )
    with zipfile.ZipFile(path, "w") as z:
        z.writestr(zipfile.ZipInfo("mimetype"), MIME)
        z.writestr("content.xml", content, compress_type=zipfile.ZIP_DEFLATED)
        z.writestr("META-INF/manifest.xml", manifest, compress_type=zipfile.ZIP_DEFLATED)


def note(n: int, body: str) -> str:
    return (
        f'<text:note text:id="ftn{n}" text:note-class="footnote">'
        f"<text:note-citation>{n}</text:note-citation><text:note-body>{body}</text:note-body></text:note>"
    )


out = sys.argv[1]
link = note(
    1,
    '<text:p>See also <text:a xlink:type="simple" xlink:href="https://example.org/annex">'
    "the annex</text:a> of the manual.</text:p>",
)
paragraphs = note(
    2,
    "<text:p>First paragraph.</text:p>"
    "<text:p>Second paragraph,<text:line-break/>second<text:s/>line.</text:p>",
)
write(
    os.path.join(out, "odt_footnote_runs.odt"),
    f"<text:p>A cited sentence.{link}</text:p><text:p>Another one.{paragraphs}</text:p>",
)
