"""One warm model cache per ``DocumentConverter``, shared by PDF, image and
``convert_archive`` and primed by ``initialize_pipeline`` — instead of a
separate Python ``pdf_pipeline`` slot holding a second model set."""

import io
import zipfile
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[3]
MODELS = REPO / ".models"
PDF = REPO / "tests/data/pdf/sources/normal_4pages.pdf"
SMALL_PDF = REPO / "tests/data/pdf/sources/base14_fonts.pdf"

docling_rs = pytest.importorskip("docling_rs")


def _models_ready():
    return any((MODELS / m).exists() for m in ("layout_heron.onnx", "layout_heron_int8.onnx"))


def test_initialize_pipeline_non_ml_is_noop_without_models():
    from docling_rs import DocumentConverter, InputFormat

    conv = DocumentConverter()
    conv.initialize_pipeline(InputFormat.MD)
    for _ in range(2):
        result = conv.convert_bytes("note.md", b"# Warm heading\n")
        assert result.status == "success"
        assert "Warm heading" in result.document.export_to_markdown()


def test_image_priming_then_pdf_and_page_windows_share_cache(monkeypatch):
    if not _models_ready():
        pytest.skip("ML models not fetched")
    monkeypatch.setenv("DOCLING_RS_MODELS_DIR", str(MODELS))
    from docling_rs import DocumentConverter, InputFormat

    conv = DocumentConverter(text_layer_only=True)
    # Priming "image" must prime the cache PDF conversions also lease.
    conv.initialize_pipeline(InputFormat.IMAGE)

    # A per-call window after priming still narrows to page 2 only, and does
    # not stick to the next unbounded conversion.
    windowed = conv.convert(PDF, page_range=(2, 2))
    assert set(windowed.confidence.pages) == {2}
    whole = conv.convert(PDF)
    assert set(whole.confidence.pages) == {1, 2, 3, 4}

    # Archives reuse the same cached models (and convert PDF entries cleanly).
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr("a.pdf", SMALL_PDF.read_bytes())
        z.writestr("b.md", "# Inside\n")
    items = list(conv.convert_archive(buf.getvalue()))
    assert [i.outcome for i in items] == ["converted", "converted"]
