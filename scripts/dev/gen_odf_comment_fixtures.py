"""The ODF comment fixtures of #1598 / #1602 (synthetic, ODF 1.3).

    python3 scripts/dev/gen_odf_comment_fixtures.py crates/docling/tests/data/odf/sources
"""
import os
import sys
import zipfile

out = sys.argv[1]
NS = ('xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
 'xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" '
 'xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" '
 'xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" '
 'xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" '
 'xmlns:presentation="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0" '
 'xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0" '
 'xmlns:dc="http://purl.org/dc/elements/1.1/" '
 'xmlns:officeooo="http://openoffice.org/2009/office" '
 'xmlns:loext="urn:org:documentfoundation:names:experimental:office:xmlns:loext:1.0" ')
def write(path, mime, body, styles=""):
    content = f'<?xml version="1.0" encoding="UTF-8"?><office:document-content {NS} office:version="1.3"><office:automatic-styles>{styles}</office:automatic-styles><office:body>{body}</office:body></office:document-content>'
    manifest = f'<?xml version="1.0" encoding="UTF-8"?><manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3"><manifest:file-entry manifest:full-path="/" manifest:media-type="{mime}"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>'
    with zipfile.ZipFile(path, "w") as z:
        z.writestr(zipfile.ZipInfo("mimetype"), mime)
        z.writestr("content.xml", content, compress_type=zipfile.ZIP_DEFLATED)
        z.writestr("META-INF/manifest.xml", manifest, compress_type=zipfile.ZIP_DEFLATED)
ann = '<office:annotation><dc:creator>Reviewer</dc:creator><dc:date>2026-01-02T03:04:05</dc:date><text:p>Check this figure</text:p></office:annotation>'
write(os.path.join(out, "odt_comment_mixed_paragraph.odt"), "application/vnd.oasis.opendocument.text",
  f'<office:text><text:p>The total is <text:span text:style-name="T1">500</text:span> euros.{ann}</text:p><text:p>Next.</text:p></office:text>',
  '<style:style style:name="T1" style:family="text"><style:text-properties fo:font-weight="bold"/></style:style>')
sann = '<officeooo:annotation svg:x="1cm" svg:y="1cm"><dc:creator>Reviewer</dc:creator><dc:date>2026-01-02T03:04:05</dc:date><text:p>Check this figure</text:p></officeooo:annotation>'
write(os.path.join(out, "odp_slide_comment.odp"), "application/vnd.oasis.opendocument.presentation",
  f'<office:presentation><draw:page draw:name="page1"><draw:frame presentation:class="title"><draw:text-box><text:p>First title</text:p></draw:text-box></draw:frame><draw:frame presentation:class="outline"><draw:text-box><text:p>First text</text:p></draw:text-box></draw:frame>{sann}</draw:page></office:presentation>')
