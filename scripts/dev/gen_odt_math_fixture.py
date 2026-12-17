"""Build crates/docling/tests/data/odf/sources/odt_math_formulas.odt: LibreOffice Math objects (#1386), laid out
as LibreOffice 7 writes them (object parts with a math.dtd DOCTYPE,
ObjectReplacements previews)."""
import sys, zipfile

MATH = {
 "Object 1": ('<msup><mi>x</mi><mn>2</mn></msup>', 'x^2'),
 "Object 2": ('<mrow><mi>x</mi><mo stretchy="false">=</mo><mfrac><mrow><mrow><mo stretchy="false">−</mo><mi>b</mi></mrow><mo stretchy="false">±</mo><msqrt><mrow><msup><mi>b</mi><mn>2</mn></msup><mo stretchy="false">−</mo><mrow><mn>4</mn><mi>a</mi><mi>c</mi></mrow></mrow></msqrt></mrow><mrow><mn>2</mn><mi>a</mi></mrow></mfrac></mrow>',
              'x = {-b +- sqrt{b^2 - 4ac}} over {2a}'),
 "Object 3": ('<mrow><munderover><mo stretchy="false">∑</mo><mrow><mi>i</mi><mo stretchy="false">=</mo><mn>1</mn></mrow><mi>n</mi></munderover><msub><mi>α</mi><mi>i</mi></msub></mrow>',
              'sum from{i=1} to n %alpha_i'),
 "Object 4": ('<mrow><mi mathvariant="normal">sin</mi><mrow><mo fence="true" form="prefix" stretchy="true">(</mo><mi>x</mi><mo fence="true" form="postfix" stretchy="true">)</mo></mrow></mrow>',
              'sin left(x right)'),
 "Object 5": ('<mrow><mi>E</mi><mo stretchy="false">=</mo><mrow><mi>m</mi><msup><mi>c</mi><mn>2</mn></msup></mrow></mrow>', 'E = m c^2'),
}

def obj_content(body, star):
    return ('<?xml version="1.0" encoding="UTF-8"?>\n'
            '<!DOCTYPE math:math PUBLIC "-//OpenOffice.org//DTD Modified W3C MathML 1.01//EN" "math.dtd">\n'
            '<math xmlns="http://www.w3.org/1998/Math/MathML" display="block"><semantics>'
            f'{body}<annotation encoding="StarMath 5.0">{star}</annotation></semantics></math>')

NS = ('xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
      'xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" '
      'xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" '
      'xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" '
      'xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" '
      'xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" '
      'xmlns:xlink="http://www.w3.org/1999/xlink" '
      'xmlns:math="http://www.w3.org/1998/Math/MathML"')

def frame(i, name):
    return (f'<draw:frame draw:style-name="fr1" draw:name="Object{i}" text:anchor-type="as-char" '
            f'svg:y="-0.2cm" svg:width="1cm" svg:height="0.5cm" draw:z-index="{i-1}">'
            f'<draw:object xlink:href="./{name}" xlink:type="simple" xlink:show="embed" xlink:actuate="onLoad"/>'
            f'<draw:image xlink:href="./ObjectReplacements/{name}" xlink:type="simple" xlink:show="embed" xlink:actuate="onLoad"/>'
            '</draw:frame>')

content = f'''<?xml version="1.0" encoding="UTF-8"?>
<office:document-content {NS} office:version="1.3"><office:automatic-styles><style:style style:name="fr1" style:family="graphic"/></office:automatic-styles><office:body><office:text>
<text:h text:outline-level="1">Formulas</text:h>
<text:p>The square {frame(1, "Object 1")} grows.</text:p>
<text:p>{frame(2, "Object 2")}</text:p>
<text:p>Both {frame(3, "Object 3")} and {frame(4, "Object 4")} are inline.</text:p>
<text:list><text:list-item><text:p>Energy: {frame(5, "Object 5")}</text:p></text:list-item></text:list>
<text:p>Plain text after the formulas.</text:p>
</office:text></office:body></office:document-content>'''

styles = f'<?xml version="1.0" encoding="UTF-8"?>\n<office:document-styles {NS} office:version="1.3"/>'
obj_styles = ('<?xml version="1.0" encoding="UTF-8"?>\n<office:document-styles '
              'xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" office:version="1.3"/>')
entries = ''.join(
    f'<manifest:file-entry manifest:full-path="{n}/content.xml" manifest:media-type="text/xml"/>'
    f'<manifest:file-entry manifest:full-path="{n}/styles.xml" manifest:media-type="text/xml"/>'
    f'<manifest:file-entry manifest:full-path="{n}/" manifest:version="1.3" manifest:media-type="application/vnd.oasis.opendocument.formula"/>'
    f'<manifest:file-entry manifest:full-path="ObjectReplacements/{n}" manifest:media-type="application/x-openoffice-gdimetafile;windows_formatname=&quot;GDIMetaFile&quot;"/>'
    for n in MATH)
manifest = ('<?xml version="1.0" encoding="UTF-8"?>\n<manifest:manifest '
            'xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3">'
            '<manifest:file-entry manifest:full-path="/" manifest:version="1.3" manifest:media-type="application/vnd.oasis.opendocument.text"/>'
            '<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>'
            '<manifest:file-entry manifest:full-path="styles.xml" manifest:media-type="text/xml"/>'
            f'{entries}</manifest:manifest>')

out = sys.argv[1]
with zipfile.ZipFile(out, 'w') as z:
    z.writestr(zipfile.ZipInfo('mimetype', (2020, 1, 1, 0, 0, 0)), 'application/vnd.oasis.opendocument.text', zipfile.ZIP_STORED)
    def w(name, data):
        z.writestr(zipfile.ZipInfo(name, (2020, 1, 1, 0, 0, 0)), data, zipfile.ZIP_DEFLATED)
    w('content.xml', content)
    w('styles.xml', styles)
    for n, (body, star) in MATH.items():
        w(f'{n}/content.xml', obj_content(body, star))
        w(f'{n}/styles.xml', obj_styles)
        # A GDIMetaFile preview stub: LibreOffice's SVM signature, no bitmap.
        w(f'ObjectReplacements/{n}', b'VCLMTF\x01\x00')
    w('META-INF/manifest.xml', manifest)
