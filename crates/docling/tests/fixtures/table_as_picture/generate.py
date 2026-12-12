"""Regenerate the #1370 spreadsheet-page PDF fixture (reportlab).

    python3 crates/docling/tests/fixtures/table_as_picture/generate.py

cost_breakdown.pdf  one A4 page printed the way a spreadsheet prints: six
                    outlined, filled blocks (no ruling lines) of a heading and
                    four item rows, the value column standing apart from the
                    labels, and a total line — 30 distinct figures. The
                    default int8 layout graph reads every block as a picture
                    (its tables score under 0.5) and the figures vanished
                    behind `<!-- image -->`; the fp32 graph keeps the value
                    columns as tables. Every label and number is synthetic.
"""
import os
import random

from reportlab.lib.colors import Color
from reportlab.pdfgen import canvas

random.seed(1)
OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "cost_breakdown.pdf")
c = canvas.Canvas(OUT, pagesize=(595, 842), invariant=1)
BLOCKS = ["Site preparation", "Structural works", "Mechanical services",
          "Electrical services", "Finishes", "External works"]
ITEMS = ["Excavation and earthworks", "Concrete foundations", "Steel frame erection",
         "Roof structure", "Ductwork installation", "Plumbing first fix",
         "Cable containment", "Lighting circuits", "Floor finishes", "Wall linings",
         "Landscaping", "Drainage connections", "Temporary works", "Scaffolding",
         "Site welfare"]
FILL, ROW, INK = Color(0.85, 0.9, 0.97), Color(0.95, 0.95, 0.95), Color(0, 0, 0)
y = 785
for block in BLOCKS:
    h = 16 + 4 * 16 + 6
    c.setFillColor(FILL)
    c.setStrokeColor(Color(0.2, 0.2, 0.4))
    c.setLineWidth(1.5)
    c.rect(49, y - h, 380, h, fill=1, stroke=1)
    c.setFillColor(INK)
    c.setFont("Helvetica-Bold", 9)
    c.drawString(55, y - 12, block)
    c.setFillColor(FILL)
    c.rect(470, y - 16, 76, 16, fill=1, stroke=1)
    c.setFillColor(INK)
    c.drawRightString(540, y - 12, f"{random.randint(100000, 999999):,}")
    yy = y - 16
    for _ in range(4):
        c.setFillColor(ROW)
        c.rect(60, yy - 16, 360, 15, fill=1, stroke=0)
        c.setFillColor(INK)
        c.setFont("Helvetica", 8)
        c.drawString(66, yy - 11, random.choice(ITEMS))
        c.drawString(300, yy - 11, random.choice(["m3", "m2", "item", "lm", "nr"]))
        c.drawString(340, yy - 11, str(random.randint(1, 500)))
        c.drawRightString(540, yy - 11, f"{random.randint(1000, 99999):,}")
        yy -= 16
    y -= h + 30
c.setFont("Helvetica-Bold", 9)
c.drawString(55, y - 12, "Total estimated cost")
c.drawRightString(540, y - 12, "4,512,300")
c.save()
