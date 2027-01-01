---
name: docling-rs-code
description: Write code that converts documents with docling.rs from Python, Node.js, Rust or over HTTP. Use when adding PDF, Office, HTML or OCR parsing to a program, building RAG ingestion, or replacing docling, MarkItDown, Marker or MinerU with the same API.
license: MIT
---

# Writing code against docling.rs

The same engine and options sit behind every package. Pick the one for the
project's language.

| Project | Package | Guide |
|---|---|---|
| Python | `pip install docling-rs` | [docling-py](https://github.com/docling-project/docling.rs/blob/master/crates/docling-py/README.md) |
| Node.js, Bun | `npm install docling.rs` | [docling-node](https://github.com/docling-project/docling.rs/blob/master/crates/docling-node/README.md) |
| Rust | `cargo add docling` | [docling](https://github.com/docling-project/docling.rs/blob/master/crates/docling/README.md) |
| Browser | `npm install docling.rs-wasm` | [docling-wasm](https://github.com/docling-project/docling.rs/blob/master/crates/docling-wasm/README.md) |
| Anything with HTTP | `ghcr.io/docling-project/docling-rs-serve` | [docling-serve](https://github.com/docling-project/docling.rs/blob/master/crates/docling-serve/README.md) |
| C, C++, C#, Go, Java, Swift | `docling-ffi` release archives | [docling-ffi](https://github.com/docling-project/docling.rs/blob/master/crates/docling-ffi/README.md) |

## Python

```python
from docling_rs import DocumentConverter

doc = DocumentConverter().convert("report.pdf").document   # a docling_core DoclingDocument
markdown = doc.export_to_markdown()
data = doc.export_to_dict()
```

Code written for another library keeps its API; change the import:

| From | To |
|---|---|
| `from docling.document_converter import DocumentConverter` | `from docling_rs import DocumentConverter` |
| `from markitdown import MarkItDown` | `from docling_rs.markitdown import MarkItDown` |
| `from marker.converters.pdf import PdfConverter` | `from docling_rs.marker.converters.pdf import PdfConverter` |
| `from mineru.parser import parse` | `from docling_rs.mineru.parser import parse` |

`docling_rs.download_models()` fetches the PDF and OCR models once; Office,
HTML and e-mail need none.

## Node.js

```js
import { convertFileAsync } from 'docling.rs'

const { content } = await convertFileAsync('report.pdf', { to: 'markdown' })
```

## Rust

```rust
use docling::{DocumentConverter, SourceDocument};

let result = DocumentConverter::new().convert(SourceDocument::from_file("report.pdf")?)?;
println!("{}", result.document.export_to_markdown());
```

Pin the exact version (`docling = "=2.x.y"`): a minor release of 2.x may
change the Rust API. Build options with `ConvertOptions::with(|o| ...)`; the
struct is `#[non_exhaustive]`.

## HTTP

```bash
docker run -p 127.0.0.1:5001:5001 ghcr.io/docling-project/docling-rs-serve
curl -F file=@report.pdf 'localhost:5001/v1/convert?to=json'
```

The OpenAPI description is at `/openapi.yaml`, and Python docling-serve's
routes work too.

## Rules that save time

- Create one converter and keep it: it holds the loaded models, and a new one
  for each file loads them again.
- For RAG, take the built-in chunks (`to=chunks`, or the package's chunkers)
  rather than splitting Markdown: they follow the document's headings.
- For tables, read the cells from docling JSON, not from the Markdown.
- Option names are the same everywhere except for each language's casing:
  [OPTIONS.md](https://github.com/docling-project/docling.rs/blob/master/docs/OPTIONS.md).
