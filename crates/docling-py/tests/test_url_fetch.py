"""URL sources are fetched by the engine's guarded fetcher (`docling::fetch`),
not by `urllib`: `convert(url)`, `convert_archive(url)` and the MarkItDown
facade's `convert_uri` refuse a private / loopback / link-local address,
cap the body and time out, as the CLI and the servers do."""

import http.server
import threading
from pathlib import Path

import pytest

docling_rs = pytest.importorskip("docling_rs")

from docling_rs import ConversionError, DocumentConverter  # noqa: E402
from docling_rs.markitdown import MarkItDown  # noqa: E402

REPO = Path(__file__).resolve().parents[3]


@pytest.fixture
def loopback_server():
    """An HTML page on 127.0.0.1, and `/bounce` redirecting to it."""
    body = (REPO / "tests/data/html/sources/hyperlink_06.html").read_bytes()

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/bounce":
                self.send_response(302)
                self.send_header("Location", "/docs/anchors")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{server.server_address[1]}"
    server.shutdown()


def test_a_loopback_or_link_local_url_is_refused_by_default(loopback_server, monkeypatch):
    monkeypatch.delenv("DOCLING_RS_ALLOW_PRIVATE_IP_FETCH", raising=False)
    url = f"{loopback_server}/docs/anchors"
    with pytest.raises(ConversionError, match="private/loopback"):
        DocumentConverter().convert(url)
    with pytest.raises(ConversionError, match="private/loopback"):
        list(DocumentConverter().convert_archive(url))
    with pytest.raises(Exception, match="private/loopback"):
        MarkItDown().convert_uri(url)
    # A cloud metadata service's address, the classic target.
    with pytest.raises(ConversionError, match="private/loopback"):
        DocumentConverter().convert("http://169.254.169.254/latest/meta-data/")


def test_the_operator_can_lift_the_block_for_local_development(loopback_server, monkeypatch):
    monkeypatch.setenv("DOCLING_RS_ALLOW_PRIVATE_IP_FETCH", "1")
    result = DocumentConverter().convert(f"{loopback_server}/docs/anchors")
    assert result.input.file.name == "anchors.html"
    assert "Content for section 2" in result.document.export_to_markdown()
    # Redirects are followed, each hop under the same check.
    bounced = DocumentConverter().convert(f"{loopback_server}/bounce")
    assert "Content for section 2" in bounced.document.export_to_markdown()
    assert "Content for section 2" in MarkItDown().convert_uri(f"{loopback_server}/docs/anchors").markdown


def test_the_body_is_capped(loopback_server, monkeypatch):
    monkeypatch.setenv("DOCLING_RS_ALLOW_PRIVATE_IP_FETCH", "1")
    monkeypatch.setenv("DOCLING_RS_MAX_FETCH_BYTES", "64")
    with pytest.raises(ConversionError, match="exceeds 64 bytes"):
        DocumentConverter().convert(f"{loopback_server}/docs/anchors")
