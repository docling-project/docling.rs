"""The ODT metafile fixture of #1601 (synthetic, ODF 1.3): a picture stored
only as a placeable WMF, without `draw:mime-type`, between two paragraphs.

    python3 scripts/dev/gen_odt_metafile_fixture.py crates/docling/tests/data/odf/sources
"""
import os
import struct
import sys
import zipfile

MIME = "application/vnd.oasis.opendocument.text"


def wmr(func: int, *params: int) -> bytes:
    return struct.pack("<IH", 3 + len(params), func) + struct.pack(f"<{len(params)}h", *params)


def wmf() -> bytes:
    # Placeable header: key, handle, bbox (1000 x 500 units), 1000 units/inch.
    out = struct.pack("<IH4hH", 0x9AC6CDD7, 0, 0, 0, 1000, 500, 1000) + b"\0" * 6
    out += struct.pack("<9H", 1, 9, 0x0300, 0, 0, 4, 0, 0, 0)
    out += wmr(0x020B, 0, 0)  # SetWindowOrg
    out += wmr(0x020C, 500, 1000)  # SetWindowExt (y, x)
    out += wmr(0x02FC, 0, -256, 0, 0)  # green brush
    out += wmr(0x012D, 0)
    out += wmr(0x02FA, 5, 0, 0, 0, 0)  # PS_NULL pen
    out += wmr(0x012D, 1)
    out += wmr(0x0324, 3, 0, 0, 500, 0, 0, 500)  # Polygon: a triangle
    out += wmr(0)
    return out


content = (
    '<?xml version="1.0" encoding="UTF-8"?><office:document-content '
    'xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
    'xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" '
    'xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" '
    'xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" '
    'xmlns:xlink="http://www.w3.org/1999/xlink" office:version="1.3"><office:body><office:text>'
    "<text:p>Before the picture.</text:p>"
    '<text:p><draw:frame draw:name="Image1" svg:width="2.54cm" svg:height="1.27cm">'
    '<draw:image xlink:href="Pictures/10000000.wmf" xlink:type="simple"/></draw:frame></text:p>'
    "<text:p>After the picture.</text:p>"
    "</office:text></office:body></office:document-content>"
)
manifest = (
    '<?xml version="1.0" encoding="UTF-8"?><manifest:manifest '
    'xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3">'
    f'<manifest:file-entry manifest:full-path="/" manifest:media-type="{MIME}"/>'
    '<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>'
    '<manifest:file-entry manifest:full-path="Pictures/10000000.wmf" manifest:media-type=""/>'
    "</manifest:manifest>"
)
with zipfile.ZipFile(os.path.join(sys.argv[1], "odt_wmf_picture.odt"), "w") as z:
    z.writestr(zipfile.ZipInfo("mimetype"), MIME)
    z.writestr("content.xml", content, compress_type=zipfile.ZIP_DEFLATED)
    z.writestr("Pictures/10000000.wmf", wmf(), compress_type=zipfile.ZIP_DEFLATED)
    z.writestr("META-INF/manifest.xml", manifest, compress_type=zipfile.ZIP_DEFLATED)
