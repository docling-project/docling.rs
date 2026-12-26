# Small located documents built with docling-core, each saved as JSON with
# docling-core's own export_to_doclang() beside it — fixtures for the tree
# DocLang serializer's provenance (#1454). Regenerate with a newer
# docling-core to move the reference.
import sys, json, warnings
warnings.simplefilter("ignore")
from docling_core.types.doc import DoclingDocument, DocItemLabel, ProvenanceItem, BoundingBox, Size, TableData, TableCell
from docling_core.types.doc.base import CoordOrigin
out = sys.argv[1]
def prov(page, l, t, r, b, n=0):
    return ProvenanceItem(page_no=page, bbox=BoundingBox(l=l, t=t, r=r, b=b, coord_origin=CoordOrigin.TOPLEFT), charspan=(0, n))
def doc(name, pages=2):
    d = DoclingDocument(name=name)
    for p in range(1, pages + 1):
        d.add_page(page_no=p, size=Size(width=600.0, height=800.0))
    return d
def table(rows, cols):
    cells = []
    for r in range(rows):
        for c in range(cols):
            cells.append(TableCell(text=f"r{r}c{c}", start_row_offset_idx=r, end_row_offset_idx=r + 1, start_col_offset_idx=c, end_col_offset_idx=c + 1, column_header=(r == 0)))
    return TableData(num_rows=rows, num_cols=cols, table_cells=cells)
def save(d):
    open(f"{out}/{d.name}.json", "w").write(json.dumps(d.export_to_dict(), indent=2, ensure_ascii=False) + "\n")
    open(f"{out}/{d.name}.dclg", "w").write(d.export_to_doclang())

# A list whose items cross a page, then a paragraph.
d = doc("list_across_pages")
d.add_text(label=DocItemLabel.TEXT, text="Before the list.", prov=prov(1, 50, 50, 550, 70, 16))
g = d.add_list_group()
for i, (page, top) in enumerate([(1, 100), (1, 130), (2, 60), (2, 90)]):
    t = f"Item {i + 1}"
    d.add_list_item(text=t, parent=g, prov=prov(page, 60, top, 540, top + 20, len(t)))
d.add_text(label=DocItemLabel.TEXT, text="After the list.", prov=prov(2, 50, 140, 550, 160, 15))
save(d)

# A table over two pages: its rows split between the boxes.
d = doc("table_across_pages")
t = d.add_table(data=table(4, 2), prov=prov(1, 50, 400, 550, 780))
t.prov.append(prov(2, 50, 40, 550, 300))
d.add_text(label=DocItemLabel.TEXT, text="After the table.", prov=prov(2, 50, 340, 550, 360, 16))
save(d)

# A table in two boxes of one page: its columns split.
d = doc("table_two_boxes", pages=1)
t = d.add_table(data=table(3, 4), prov=prov(1, 50, 100, 290, 300))
t.prov.append(prov(1, 310, 100, 550, 300))
save(d)

# A paragraph over two columns and then the next page: a thread.
d = doc("paragraph_thread")
text = "It starts here, goes on there and ends on the next page."
it = d.add_text(label=DocItemLabel.TEXT, text=text, prov=ProvenanceItem(page_no=1, bbox=BoundingBox(l=50, t=600, r=290, b=780, coord_origin=CoordOrigin.TOPLEFT), charspan=(0, 16)))
it.prov.append(ProvenanceItem(page_no=1, bbox=BoundingBox(l=310, t=50, r=550, b=120, coord_origin=CoordOrigin.TOPLEFT), charspan=(16, 30)))
it.prov.append(ProvenanceItem(page_no=2, bbox=BoundingBox(l=50, t=50, r=290, b=90, coord_origin=CoordOrigin.TOPLEFT), charspan=(30, len(text))))
d.add_text(label=DocItemLabel.TEXT, text="A paragraph of its own.", prov=prov(2, 50, 120, 290, 140, 23))
save(d)

# Footnotes above and below their table, and one without a place.
d = doc("footnotes_by_layout", pages=1)
t = d.add_table(data=table(2, 2), prov=prov(1, 50, 300, 550, 400))
for text, box in [("Below the table.", (50, 420, 550, 440)), ("Above the table.", (50, 260, 550, 280)), ("No place.", None)]:
    f = d.add_text(label=DocItemLabel.FOOTNOTE, text=text, prov=prov(1, *box, len(text)) if box else None)
    t.footnotes.append(f.get_ref())
c = d.add_text(label=DocItemLabel.CAPTION, text="Table 1: a caption.", prov=prov(1, 50, 230, 550, 250, 19))
t.captions.append(c.get_ref())
save(d)

# Pages declared but empty before, between and after the content.
d = doc("declared_pages", pages=5)
d.add_text(label=DocItemLabel.SECTION_HEADER, text="On page two", prov=prov(2, 50, 50, 550, 80, 11))
d.add_text(label=DocItemLabel.TEXT, text="On page four.", prov=prov(4, 50, 50, 550, 80, 13))
save(d)
print("ok")
