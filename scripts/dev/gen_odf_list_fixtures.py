#!/usr/bin/env python3
"""Write our own ODF list / form fixtures (#1544, #1553):

- `lists_and_forms.fodt`: continued lists, tables with empty rows and columns
- `list_and_heading_pictures.odt`: pictures in list items and headings

    python3 scripts/dev/gen_odf_list_fixtures.py

The picture is the one of `word_media_folder.odt` next to them.
"""
import zipfile
from pathlib import Path

D = str(Path(__file__).resolve().parents[2] / "crates/docling/tests/data/odf/sources") + "/"
png=zipfile.ZipFile(D+'word_media_folder.odt'); png=[png.read(n) for n in png.namelist() if n.endswith('.png')][0]
NS=' '.join(f'xmlns:{a}="urn:oasis:names:tc:opendocument:xmlns:{b}:1.0"' for a,b in [('office','office'),('style','style'),('text','text'),('table','table'),('draw','drawing'),('svg','svg-compatible')])+' xmlns:xlink="http://www.w3.org/1999/xlink"'
lv=lambda n,f,s:f'<text:list-level-style-number text:level="{n}" style:num-format="{f}" style:num-suffix="{s}"/>'
ST=f'<office:automatic-styles><text:list-style style:name="LR">{lv(1,"i",".")}{lv(2,"a",")")}</text:list-style><text:list-style style:name="LB"><text:list-level-style-bullet text:level="1" text:bullet-char="•"/></text:list-style></office:automatic-styles>'
li=lambda *c,a='':f'<text:list-item{a}>{"".join(c)}</text:list-item>'
p=lambda t:f'<text:p>{t}</text:p>'
L=lambda *i,s='LR',a='':f'<text:list text:style-name="{s}"{a}>{"".join(i)}</text:list>'
C=' text:continue-numbering="true"'
cell=lambda t='':f'<table:table-cell>{p(t) if t else "<text:p/>"}</table:table-cell>'
row=lambda *c:f'<table:table-row>{"".join(c)}</table:table-row>'
T=lambda n,*r:f'<table:table table:name="t"><table:table-column table:number-columns-repeated="{n}"/>{"".join(r)}</table:table>'
body=''.join([
 '<text:h text:outline-level="1">Continued numbering</text:h>',
 L(li(p('First')),li(p('Second'),L(li(p('Second a')))),a=' xml:id="list1"'), p('Between.'),
 L(li(p('Third')),a=C),
 p('Then inside an item.'),
 L(li(L(li(p('Third a'))))  ,a=C), p('Between.'),
 L(li(L(li(p('Third b')))),li(p('Fourth')),a=C),
 L(li(p('A bullet')),s='LB'),
 L(li(p('Fifth')),a=' text:continue-list="list1"'),
 p('A list of its own.'),
 L(li(p('One')),li(p('Two'))),
 p('Restarted.'),
 L(li(p('One'),a=' text:start-value="1"'),li(p('Seven'),a=' text:start-value="7"'),li(p('Eight')),a=C),
 '<text:h text:outline-level="1">Forms</text:h>',
 T(2,row(cell('Name:'),cell()),row(cell('Phone:'),cell()),row(cell(),'<table:table-cell/>')),
 p('Empty columns, repeated.'),
 T(4,row(cell('Total'),'<table:table-cell table:number-columns-repeated="3"/>')),
 p('A nested form.'),
 T(1,row('<table:table-cell>'+T(2,row(cell(),cell()),row(cell(),cell()))+'</table:table-cell>')),
])
open(D+'lists_and_forms.fodt','w').write(f'<?xml version="1.0" encoding="UTF-8"?>\n<office:document {NS} office:version="1.3" office:mimetype="application/vnd.oasis.opendocument.text">\n{ST}\n<office:body><office:text>\n'+body.replace('<text:h ','\n<text:h ').replace('<text:p>Be','\n<text:p>Be').replace('<text:list text:style','\n<text:list text:style').replace('<table:table t','\n<table:table t')+'\n</office:text></office:body>\n</office:document>\n')
im='<draw:frame draw:name="p" svg:width="1in" svg:height="1in"><draw:image xlink:href="Pictures/p.png"/></draw:frame>'
b2=''.join([f'<text:h text:outline-level="1">Heading {im}</text:h>',
 L(li(p('One '+im)),li(p(im)),li(p('Three'),L(li(p('Nested '+im)),li(p('Nested two')))),li(p('Four'))), p('End '+im)])
z=zipfile.ZipFile(D+'list_and_heading_pictures.odt','w',zipfile.ZIP_DEFLATED)
def w(n,d,c=zipfile.ZIP_DEFLATED): z.writestr(zipfile.ZipInfo(n,(2026,1,1,0,0,0)),d,c)
w('mimetype','application/vnd.oasis.opendocument.text',zipfile.ZIP_STORED)
w('content.xml',f'<?xml version="1.0" encoding="UTF-8"?><office:document-content {NS} office:version="1.3">{ST}<office:body><office:text>{b2}</office:text></office:body></office:document-content>')
w('META-INF/manifest.xml','<?xml version="1.0" encoding="UTF-8"?><manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.text"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/><manifest:file-entry manifest:full-path="Pictures/p.png" manifest:media-type="image/png"/></manifest:manifest>')
w('Pictures/p.png',png); z.close()
