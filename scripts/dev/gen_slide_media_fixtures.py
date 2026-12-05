#!/usr/bin/env python3
"""Generate the slide-media fixtures (#1286 K4, docling#4752): a video or audio
object on a slide is a track, its preview picture the cover.

- crates/docling/tests/data/pptx/sources/slide_media.pptx — python-pptx's
  add_movie, as docling's tests/test_backend_pptx_media.py builds its decks:
  an embedded video, an audio clip (a:audioFile; python-pptx stores the part
  as an .mp4, so it is audio/mp4), a linked video, two more videos.
- crates/docling/tests/data/odf/sources/slide_media.odp — odfdo, as
  tests/test_backend_odp_media.py does: an embedded video with a preview, a
  linked audio file without one under LibreOffice's generic media type, a
  .3gp video (an unsupported container: it stays a picture).

Usage: python gen_slide_media_fixtures.py <tmpdir>   (needs python-pptx, odfdo, Pillow)
"""
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def pptx(tmp: Path, out: Path) -> None:
    import sys
    from pathlib import Path
    from pptx import Presentation
    from pptx.util import Inches
    from pptx.oxml.ns import qn
    from pptx.opc.constants import RELATIONSHIP_TYPE as RT

    P14 = "{http://schemas.microsoft.com/office/powerpoint/2010/main}media"
    prs = Presentation()

    def slide_with(title, name, mime):
        media = tmp / name
        media.write_bytes(b"not decoded by the backend")
        slide = prs.slides.add_slide(prs.slide_layouts[6])
        tb = slide.shapes.add_textbox(Inches(1), Inches(0.5), Inches(6), Inches(1))
        tb.text_frame.text = title
        shape = slide.shapes.add_movie(str(media), Inches(1), Inches(2), Inches(4), Inches(2.25), mime_type=mime)
        return slide, shape

    slide_with("An embedded video", "clip.mp4", "video/mp4")
    _, audio = slide_with("An audio clip", "tone.mp3", "audio/mpeg")
    audio._element.xpath("./p:nvPicPr/p:nvPr/a:videoFile")[0].tag = qn("a:audioFile")
    slide, shape = slide_with("A linked video", "linked.mp4", "video/mp4")
    link = "https://example.com/talk.mp4"
    vr = slide.part.relate_to(link, RT.VIDEO, is_external=True)
    mr = slide.part.relate_to(link, RT.MEDIA, is_external=True)
    shape._element.xpath("./p:nvPicPr/p:nvPr/a:videoFile")[0].set(qn("r:link"), vr)
    p14 = next(shape._element.iter(P14))
    del p14.attrib[qn("r:embed")]
    p14.set(qn("r:link"), mr)
    slide_with("A legacy container", "clip.wmv", "video/x-ms-wmv")
    slide_with("An unsupported container", "clip.3gp", "video/3gpp")
    prs.save(out)


def odp(tmp: Path, out: Path) -> None:
    import sys
    from pathlib import Path
    from PIL import Image
    from odfdo import Document as OdfDocument, DrawPage, Element, Frame


    def plugin(href, mime):
        return Element.from_tag(
            f'<draw:plugin xlink:href="{href}" xlink:type="simple" xlink:show="embed"'
            f' xlink:actuate="onLoad" draw:mime-type="{mime}">'
            '<draw:param draw:name="Loop" draw:value="false"/></draw:plugin>')

    odf = OdfDocument("presentation")
    odf.body.clear()
    img = tmp / "preview.png"; Image.new("RGB", (32, 18), "blue").save(img)
    video = tmp / "clip.mp4"; video.write_bytes(b"not decoded by the backend")
    media_path = odf.add_file(str(video))
    f1 = Frame.image_frame(odf.add_file(str(img)), size=("8cm", "4.5cm"))
    f1.insert(plugin(media_path, "video/mp4"), position=0)
    p1 = DrawPage("page1", name="Video"); p1.append(f1); odf.body.append(p1)
    f2 = Frame(size=("2cm", "2cm"), position=("1cm", "1cm"))
    f2.append(plugin("../sounds/tone.mp3", "application/vnd.sun.star.media"))
    p2 = DrawPage("page2", name="Audio"); p2.append(f2); odf.body.append(p2)
    g3 = tmp / "clip.3gp"; g3.write_bytes(b"x")
    f3 = Frame.image_frame(odf.add_file(str(img)), size=("8cm", "4.5cm"))
    f3.insert(plugin(odf.add_file(str(g3)), "video/3gpp"), position=0)
    p3 = DrawPage("page3", name="Unsupported"); p3.append(f3); odf.body.append(p3)
    odf.save(str(out))


if __name__ == "__main__":
    tmp = Path(sys.argv[1])
    tmp.mkdir(parents=True, exist_ok=True)
    data = ROOT / "crates/docling/tests/data"
    pptx(tmp, data / "pptx/sources/slide_media.pptx")
    odp(tmp, data / "odf/sources/slide_media.odp")
