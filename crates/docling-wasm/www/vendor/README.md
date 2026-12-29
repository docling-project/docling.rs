# Vendored scripts

The demo is a static page with no build step, so the two libraries its
Markdown preview needs (`../preview.js`) are kept here as files and loaded
from the page's own origin — the preview works offline and asks no other host
for anything.

| File | Package | Version | Licence |
| --- | --- | --- | --- |
| `marked.esm.js` | [marked](https://github.com/markedjs/marked) — `lib/marked.esm.js` | 18.4.1 | MIT (`marked.LICENSE.md`) |
| `purify.es.js` | [DOMPurify](https://github.com/cure53/DOMPurify) — `dist/purify.es.mjs` | 3.5.1 | Apache-2.0 or MPL-2.0 (`dompurify.LICENSE`) |

They are the versions `crates/docling-rag/web/package-lock.json` pins, byte for
byte, and CI's `rag-web` job fails when a copy differs from the installed
package. After a version moves there:

```bash
cd crates/docling-rag/web && npm ci
cp node_modules/marked/lib/marked.esm.js   ../../docling-wasm/www/vendor/marked.esm.js
cp node_modules/dompurify/dist/purify.es.mjs ../../docling-wasm/www/vendor/purify.es.js
cp node_modules/marked/LICENSE    ../../docling-wasm/www/vendor/marked.LICENSE.md
cp node_modules/dompurify/LICENSE ../../docling-wasm/www/vendor/dompurify.LICENSE
```

and the versions in the table above. (`purify.es.mjs` is stored as `.js`: every
static host serves that with a JavaScript MIME type.)
