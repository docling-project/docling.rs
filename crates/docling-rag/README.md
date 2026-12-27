# docling-rag

A pluggable **Retrieval-Augmented-Generation** subsystem built on the
[`docling.rs`](../docling) document converter.

Pipeline:

```
source → convert to Markdown → chunk → embed → vector store → retrieve → (answer)
```

Every external dependency is a trait with swappable backends, so you can mix and
match a database, embedder, LLM, document source, and message queue without
touching the pipeline.

## Quickstart: Docker

The image `ghcr.io/docling-project/docling-rs-rag` (#1363; `-cuda` for
NVIDIA GPUs) is the server, its web app and the document-conversion models.
Two values are required — an API key and the master key that seals the
secrets you set from the browser:

```bash
docker run -d -p 127.0.0.1:8080:8080 \
  -v rag-data:/data -v ~/Documents:/library:ro \
  -e RAG_API_KEYS=change-me -e RAG_MASTER_KEY="$(openssl rand -base64 32)" \
  ghcr.io/docling-project/docling-rs-rag
```

Open <http://localhost:8080>, enter the key, and set up the rest in the
browser: **Settings** (embedding model, LLM, the store — each with **Test
connection**), **Connections** (Google Drive), **Collections** (a folder
under `/library`, or a Drive folder), then **Search** and **Chat**. State
and the default SQLite index live in `/data`.

Ready setups in [`examples/docker-compose/rag/`](../../examples/docker-compose/rag/):

| Scenario | Stack |
|---|---|
| a private library — nothing leaves the host | docling-rag + PostgreSQL/pgvector + Ollama (embeddings and answers) |
| one container | docling-rag on SQLite, models from an Ollama on the host or any OpenAI-compatible API |
| managed services | docling-rag + PostgreSQL, Pinecone, an embeddings API, a cloud LLM |

## Quickstart: index a folder and search it

No services needed — the deterministic `hash` embedder and bundled SQLite let you
try the whole pipeline on any folder of documents (Markdown, PDF¹, DOCX, HTML, …)
in a minute:

```bash
cp .env.example .env         # optional; every key has a default

# 1. point at any documents folder, pick the offline embedder, set an API key
export RAG_SOURCE_PATH=~/Documents/notes
export RAG_EMBED_PROVIDER=hash          # offline; see below for real embeddings
export RAG_API_KEYS=dev-key

# 2. ingest: convert -> chunk -> embed -> store (SQLite at data/rag.db)
cargo run -p docling-rag -- ingest

# 3. search from the CLI — answers with the LLM when one is configured (RAG_LLM_*),
#    otherwise lists the retrieved chunks (--chunks forces the list)
cargo run -p docling-rag -- query "what did I write about budgets?" --mode hybrid
cargo run -p docling-rag -- stats

# 4. ... or serve the REST API (ingests first thanks to --ingest)
cargo run -p docling-rag -- serve --ingest
curl -H 'X-Api-Key: dev-key' 'http://127.0.0.1:8080/api/search?q=budgets&mode=hybrid&k=5'
```

For real semantic quality, install [Ollama](https://ollama.com), run
`ollama pull bge-m3`, and drop the `RAG_EMBED_PROVIDER=hash` override — Ollama +
`bge-m3` (1024-dim) is the default. Re-ingest after switching embedders (vectors
must all come from the same model): `rm -rf data/ && cargo run -p docling-rag -- ingest`.

¹ PDF/image inputs additionally need the pdfium + ONNX models — see
["Getting the ML models"](../../README.md#getting-the-ml-models) in the root README.

## REST API

`docling-rag serve` exposes the store over HTTP. Authentication uses a static
API-key list from config (`RAG_API_KEYS`, comma-separated); send the key as
`X-Api-Key: <key>`, `Authorization: Bearer <key>`, or — for links a browser
opens directly, where no header can be set — `?api_key=<key>`. The server
refuses to start with an empty key list; `GET /` (the web app),
`GET /health` and `GET /oauth/callback` (Google's redirect, admitted by its
one-time `state`) are the only public routes.

**The web app** (#1362) — `GET /` serves the whole admin and search
interface as one self-contained page, built from `web/` (Vite + Preact,
everything inlined) and embedded in the binary: no Node at run time, no
external assets, and a Content-Security-Policy that keeps the browser on
this origin (a converted document's Markdown cannot load remote images).
The API key is entered once and kept in the browser's `localStorage`, with
UI preferences — nothing else is stored client-side. Screens:

- **Search** — vector, keyword, hybrid, multi-query and HyDE, top-k, a
  collection filter, an optional LLM rerank, the LLM answer with clickable
  `[n]` citations, each passage with its neighbours and a link to its
  document and its source.
- **Chat** — a conversation over the documents: a follow-up question is
  rewritten into a standalone query, answers cite their passages (a
  citation opens the passage, its document and the original), or
  search-only without an LLM. The history lives in the page.
- **Documents** — the corpus a page at a time (the server filters and
  counts: collection, folder, file type, indexing dates, title/path text),
  stays responsive at 100k+ documents; one document rendered from its
  Markdown (sanitized) with its metadata, source link and delete; upload
  with docling's enrichment toggles; the files that failed to convert and
  why.
- **Collections** — sync state, counters and the file being converted,
  live from the event stream; create / edit with a folder picker (a server
  directory, or a Drive folder through a connection), include / exclude
  globs, MIME types, poll interval; sync now, pause / resume, delete; a
  collection's files with their status.
- **Connections** — connect Google Drive in the browser (OAuth) or add a
  service-account key; each connection's account and state.
- **Settings** — every setting with its origin (`env`, `stored`,
  `default`), secrets write-only; the document store and vector index, the
  embedding model and the LLM each with **Test connection** before saving;
  moving the store or the model asks before rebuilding the index; webhooks
  with a test delivery and their delivery log.

Run it against a dev server with hot reload: `cd web && npm ci && npm run
dev` (proxies the API to `RAG_DEV_API`, default `http://127.0.0.1:8080`).
After a change, `npm run build` and commit `web/dist/index.html` — CI fails
when the committed build is stale.

| Method | Path                  | Description                                     |
|--------|-----------------------|-------------------------------------------------|
| GET    | `/`                   | the web app (no auth; one self-contained page)  |
| GET    | `/health`             | liveness probe (no auth); `llm: true/false` + `llm_model` say whether answer synthesis is configured (an LLM key, or a base URL of a local server) — the UI greys out "LLM answer" with that reason when it is not |
| GET    | `/api/stats`          | document / chunk counts                         |
| GET    | `/api/documents`      | all documents with metadata + processing metrics; with `offset` / `limit` one page `{documents, total}`, newest first, filtered by `collection`, `folder`, `ext`, `since`, `until`, `q` (title or path) |
| POST   | `/api/documents`      | `?name=file.pdf` (+ optional `enrich_pictures`/`enrich_code`/`enrich_formulas=true`), raw file bytes as the body → full ingest (convert, chunk, embed); dedups identical content |
| GET    | `/api/documents/{id}` | one document by id                              |
| GET    | `/api/documents/{id}/markdown` | the parsed Markdown as stored at ingest, served as `text/markdown`; while the document still converts, the part converted so far with `X-Docling-Partial: true` (`GET /api/documents/{id}` then carries its `live` progress) |
| DELETE | `/api/documents/{id}` | remove the document and all its chunks          |
| GET    | `/api/search`         | `?q=…&mode=…&k=…` — mode: `vector`, `bm25`, `hybrid`, `multi-query`, `hyde` |
| POST   | `/api/search`         | `{"query": "…", "mode": "hybrid", "top_k": 5, "answer": false, "extend": false, "rerank": false, "collection": "…"}` |
| POST   | `/api/chat`           | `{"messages": [{"role": "user", "content": "…"}, …], "mode?", "top_k?", "collection?", "answer": true, "rerank": false, "extend": false}` → `{query, answer, citations}` |
| POST   | `/api/settings/test`  | `{"target": "store" \| "embed" \| "llm", "changes": {…}}`: try a configuration without storing it → `{ok, detail, ms}` |
| GET    | `/api/files`          | file entries across collections: `?status=failed`, `collection`, `q`, `offset`, `limit` |
| GET    | `/api/sources/folder/dirs` | the server-side folder picker: `?path=` (top: `RAG_FOLDER_ROOTS`, else `/`) |
| GET, PUT | `/api/settings`     | settings with their source (`stored` / `env` / `default`); PUT `{key: value \| null}`, `?reindex=true` — see below |
| GET, POST | `/api/collections` | watched collections with their status; create one |
| GET, PUT, DELETE | `/api/collections/{id}` | one collection; update; delete it **with every document it indexed** |
| POST   | `/api/collections/{id}/sync` | sync now (`?wait=true` answers with the report) |
| POST   | `/api/collections/{id}/pause`, `/resume` | stop / restart watching (documents stay searchable) |
| GET    | `/api/collections/{id}/files` | the file index: each file's state, document and error |
| GET, POST | `/api/webhooks`    | webhooks; create one (the signing secret is returned once) |
| GET, PUT, DELETE | `/api/webhooks/{id}` | one webhook; update; delete |
| GET    | `/api/webhooks/{id}/deliveries` | its last 50 deliveries |
| POST   | `/api/webhooks/{id}/test` | send one `webhook.test` event now (one attempt) and record it |
| GET    | `/api/events`         | WebSocket: the event stream (`?collection=…`, `?types=document.*`) |

With `"answer": true` (or `?answer=true`) the LLM synthesizes a grounded answer
from the retrieved chunks (needs an LLM; `multi-query`/`hyde` modes need it
too). The LLM client speaks the OpenAI-compatible `/chat/completions`
protocol, so any such endpoint works: OpenRouter with `RAG_LLM_API_KEY`
(keys start with `sk-or-`), a native DeepSeek key with
`RAG_LLM_BASE_URL=https://api.deepseek.com` and `RAG_LLM_MODEL=deepseek-chat`
(a `sk-…` DeepSeek key sent to openrouter.ai gets 401), or a local Ollama with
`RAG_LLM_BASE_URL=http://localhost:11434/v1` and no key at all. The
`OPENROUTER_*` names are still read. `"collection"` (an id, comma-separated
ids or a list) restricts the search — and the answer — to those collections. Responses are JSON: `{query, mode, results: [{score, chunk, document}], answer?}` — `document` names the hit's document (`id`, `title`, `path`, `source_uri`, `source_url`).
`"rerank": true` lets the LLM reorder three times `top_k` candidates and
keeps `top_k` (one completion; numbers it leaves out keep their retrieval
order). Both answers carry `timings` — milliseconds per stage: `embed_ms`
(the query's embedding; `embed_cached` counts those the query cache
answered), `vector_ms`, `keyword_ms`, `llm_query_ms` (a chat rewrite,
multi-query, HyDE), `rerank_ms`, `llm_answer_ms`, `total_ms` — which the
web app shows under each answer. `POST /api/chat` answers the last user message of a conversation:
with earlier turns it first rewrites the question into a standalone query
(the answer reports it as `query`), then answers from the passages with the
recent turns as context, citing `[n]` = `citations[n-1]`; `"answer": false`
retrieves only. The server keeps no conversation.
With `"extend": true` each result additionally carries a `context` string —
the hit widened with its ordinal neighbors (one chunk before, one after,
same document; the UI's "extend context" checkbox). Purely presentational:
scoring and the LLM answer still see the original chunks, and adjacent
window chunks may repeat their configured overlap.

```bash
curl -s -H 'X-Api-Key: dev-key' \
  -H 'Content-Type: application/json' \
  -d '{"query": "how does hybrid search work?", "mode": "multi-query", "answer": true}' \
  http://127.0.0.1:8080/api/search
```

## Features

| Concern      | Trait            | Backends                                                        |
|--------------|------------------|-----------------------------------------------------------------|
| Chunking     | `Chunker`        | **window** (Markdown sliding window, size 300 + 5% overlap, streaming; default), docling's `hierarchical` / `hybrid` (`RAG_CHUNKER`) |
| Embeddings   | `Embedder`       | **Ollama** (default, bge-m3, 1024-d), any OpenAI-compatible `/v1/embeddings`, Gemini, local ONNX, hash |
| Document store | `DocStore`     | **SQLite** (default), PostgreSQL, MongoDB, in-memory — documents, chunk texts, keyword search, server state |
| Vector index | `VectorIndex`    | **sqlite-vec** (default), pgvector, Pinecone, MongoDB Atlas Vector Search, in-memory |
| Retrieval    | `Retriever`      | vector, BM25, **Hybrid** (RRF), Multi-Query fusion, HyDE       |
| LLM          | `ChatModel`      | OpenRouter (default model `deepseek/deepseek-chat`)                          |
| Sources      | `DocumentSource` | **folder** (default), FTP, SFTP                                 |
| Watched collections | `WatchedSource` | local **folder**, **Google Drive** (OAuth or service account; change feed) |
| Queues       | `MessageQueue`   | **in-process** (default), RabbitMQ, Redis pub/sub              |

`RAG_CHUNKER` selects the chunking strategy. The default `window` slides a
fixed-size window (`RAG_CHUNK_SIZE` / `RAG_CHUNK_OVERLAP`) over the converted
Markdown and never crosses a heading; it chunks **streaming**, overlapping
page conversion with embedding. `hierarchical` and `hybrid` run docling's
structure-aware chunkers (`docling::chunker`) over the document tree instead —
one chunk per document item with its heading path, tables triplet-serialized;
`hybrid` additionally splits/merges against a real token budget
(`RAG_CHUNK_SIZE` tokens counted by a HuggingFace `tokenizer.json` —
`RAG_CHUNK_TOKENIZER`, or `models/chunk/tokenizer.json` as fetched by
`scripts/install/download_dependencies.sh`). These two need the complete
document tree, so conversion is whole-document — but their chunks **stream**
into embedding as the chunkers produce them, overlapping chunking with
embedding like the `window` path. They have no overlap concept
(`RAG_CHUNK_OVERLAP` applies to `window` only, matching docling's own
chunkers), and put the heading path and source item refs in each chunk's
metadata.

Documents and chunk texts live in the **document store**, embeddings in the
**vector index** — see [Storage](#storage-document-store-and-vector-index).

### Advanced retrieval

- **Keyword search** (`bm25` mode) runs in the document store by default
  (`RAG_KEYWORD_SEARCH=database`): SQLite FTS5 (its BM25 ranking), a
  Postgres `tsvector` with a GIN index (`ts_rank_cd`, the `simple`
  configuration — no stemming or stop words, any language), a MongoDB text
  index (`textScore`). Nothing is held in memory, so it scales with the
  database. `RAG_KEYWORD_SEARCH=memory` (and the memory store) use Okapi BM25
  over an in-memory **inverted index** of every chunk instead — identical
  scores on every backend, for small corpora and evaluation; it is built on
  first use and rebuilt when the corpus changes or `RAG_BM25_K1` /
  `RAG_BM25_B` change.
- **Hybrid** — fuses dense vector search with sparse BM25 via Reciprocal Rank Fusion.
- **Multi-Query (fusion)** — the LLM rewrites the question into several diverse
  queries; each is retrieved and the results are fused with RRF.
- **HyDE** — the LLM writes a hypothetical answer whose embedding drives the search.

## Processing metrics

Every ingested document records per-phase processing metrics in its JSON
`metadata` column (under `"metrics"`), so new metrics can be added later without
a schema migration: source file size, page count (PDF pages, PPTX slides, XLSX
sheets), word count, chunk count, and per-phase `seconds` / `words_per_sec` for
**parsing**, **chunking** and **embedding** — plus `pages_per_sec` for parsing
when the format has pages.

```json
"metrics": {
  "file_bytes": 170934, "pages": 4, "words": 311, "chunks": 2, "embedded_words": 316,
  "parsing":   { "seconds": 0.006, "words_per_sec": 51262.6, "pages_per_sec": 659.3 },
  "chunking":  { "seconds": 0.0,   "words_per_sec": 1119506.4 },
  "embedding": { "seconds": 0.0,   "words_per_sec": 1730381.9 }
}
```

`docling-rag stats` prints these as a per-document table.

## Storage: document store and vector index

Storage is two parts (#1360): a **document store** — documents with their
metadata and parsed Markdown, chunk texts, keyword search, and the server's
own state (settings, collections, webhooks) — and a **vector index**, one
embedding per chunk with its document and collection, so a collection
search filters in the index. `RAG_DB_BACKEND` / `RAG_DATABASE_URL` pick the
document store, `RAG_VECTOR_BACKEND` the index (default: the database's
own).

| Document store (`RAG_DB_BACKEND`) | Vector index (`RAG_VECTOR_BACKEND`) | Notes |
|---|---|---|
| `sqlite` (default) | `sqlite-vec` (default) | one file, zero services; KNN in a `vec0` table, collection as a metadata column, FTS5 keyword search |
| `postgres` | `pgvector` (default) | `chunk_vectors` with an HNSW index (≤ 2000 dimensions), `tsvector` + GIN keyword search |
| `mongodb` | `atlas` (default) | MongoDB Atlas, or a deployment with `mongot`; `$vectorSearch`, index created on open |
| `mongodb` | `pinecone` / `memory` | plain MongoDB (no vector search) as the document store; `$text` keyword search |
| any | `pinecone` | your Pinecone index: `PINECONE_INDEX_HOST`, `PINECONE_API_KEY`, `PINECONE_NAMESPACE` |
| any | `memory` | vectors in process memory, rebuilt by re-ingesting — tests and small setups |

- Deleting a document deletes its vectors first; a vector delete that fails
  (the index is unreachable) leaves a tombstone that every collection sync
  retries, and a vector whose chunk is gone is never returned meanwhile.
- An index created for another dimension is refused on open
  (`RAG_EMBED_DIM` must match it).
- Databases written before the split are migrated in place on open: SQLite's
  `chunks_vec` moves to `chunk_vectors` (with the collection) and its chunks
  are indexed for FTS5; Postgres's `chunks.embedding` column moves to
  `chunk_vectors` and is dropped.
- **Pinecone**: create the index yourself — dimension `RAG_EMBED_DIM`, metric
  `cosine` — and give its data-plane host (the console's
  `https://<index>-<project>.svc.<region>.pinecone.io`). Vector ids are
  `{document}#{chunk}`, so serverless indexes delete by prefix; pod indexes
  delete by a metadata filter. Build with `--features pinecone`.
- **MongoDB**: `RAG_DATABASE_URL=mongodb://…` (or `mongodb+srv://…`),
  `RAG_MONGODB_DATABASE` (default `docling_rag`), `RAG_ATLAS_INDEX` (the
  vector search index, default `chunk_vectors`). One BSON document holds a
  document with its parsed Markdown, so MongoDB's 16 MB limit bounds it.
  Build with `--features mongodb`.

**Embeddings from any OpenAI-compatible endpoint**: `RAG_EMBED_PROVIDER=openai`
with `RAG_EMBED_BASE_URL` (default `https://api.openai.com/v1`; Ollama's
`http://localhost:11434/v1`, vLLM, TEI, LM Studio …), `RAG_EMBED_API_KEY`
(none for a local server), `RAG_EMBED_MODEL`, `RAG_EMBED_DIM` (checked
against every response) and `RAG_EMBED_BATCH` (texts per request, 64). The
embedding model and the LLM are configured independently.

**Large corpora.** `GET /api/documents?offset=…&limit=…&collection=…` pages
the documents (newest first, the parsed Markdown left in the database);
keyword search, vector search and the collection filter all run in the
database; a collection's files are indexed in parallel up to
`RAG_INGEST_CONCURRENCY`, each file's state stored as it finishes, so an
interrupted sync resumes where it stopped. A large PDF resumes *inside*
the document too: it converts `RAG_PDF_WINDOW_PAGES` pages at a time
(default 25; `ingest.pdf_window_pages` in Settings, `0` = one pass), and
once a window's chunks are stored a checkpoint — pages done, the chunker's
state, the Markdown so far — is written to the pending document, so after
a restart the same file continues at the next window instead of page 1
(a changed file, embedder or chunker starts over). The PDF models load once
per server and serve every document; the pages of a window convert in
parallel on `RAG_PDF_WORKERS` page workers (`ingest.pdf_workers`; unset =
docling's sizing: half the cores on the CPU, one under a CUDA GPU, where
each extra worker is another set of models in GPU memory). Windows are
separate conversions, so a paragraph or table running over a window's last
page is split there — one seam per window. At 100 000 documents every
search mode answers in 100–200 ms on SQLite and ~110 ms on PostgreSQL
(vector search alone: 40 ms vs 2 ms — sqlite-vec compares every vector,
pgvector walks an HNSW index, so a corpus past a few hundred thousand
chunks wants pgvector, Atlas or Pinecone); the numbers are in
[`docs/PERFORMANCE.md`](../../docs/PERFORMANCE.md#rag-at-scale).

## Watched collections, settings, events and webhooks

`docling-rag serve` keeps its own state in the same database (#1359): the
settings changed at run time, the watched collections and their file
indexes, the webhooks and their delivery log.

While a collection syncs, `GET /api/collections` carries its `live` state —
files queued and finished, and each file being converted with its stage and
percentage (the web app shows them as progress bars); the file index itself
is written as each file finishes.

**Collections.** A collection is a source the server watches and keeps
indexed — a directory on the server (`"kind": "folder"`, any mount works)
or a Google Drive folder (`"kind": "gdrive"`, [below](#google-drive-collections));
S3, OneDrive and Dropbox follow on the same model.

```bash
curl -s -H 'X-Api-Key: dev-key' -H 'Content-Type: application/json' \
  -d '{"name": "contracts", "root": "/srv/contracts",
       "include": ["**/*.pdf", "**/*.docx"], "exclude": ["drafts/**"],
       "poll_secs": 300}' \
  http://127.0.0.1:8080/api/collections
```

**Conversion settings.** Each collection carries how its PDFs and images
are converted — the web app's "PDF & image conversion" row, the WASM demo's
switches:

```json
"conversion": {"ocr_lang": "cyrillic", "table_former": true,
               "pdf_structure": true, "force_ocr": false}
```

`ocr_lang` is empty (the server's `RAG_OCR_LANG`), `en`, `ch` (PP-OCR),
`cyrillic` (Tesseract `rus+eng` — the PP-OCR models read no Cyrillic) or
`cyrillic-old` (Tesseract's `script/Cyrillic`: every Cyrillic language and the
pre-1918 `і`; no Tesseract model knows `ѣ`, which reads as `ћ`/`ъ`). The
docling-rag images bundle Tesseract with those models; a bare host needs
`tesseract-ocr` + `tesseract-ocr-rus` / `-script-cyrl`, and a collection saved
without them answers with a `warning`. `table_former: false` keeps the
geometric table reconstruction alone; `pdf_structure: false` reads a PDF that
has a text layer from it alone (no layout model — fast, flat paragraphs; a
scan still gets the full pipeline); `force_ocr` OCRs every page from its
image — what a scan carrying someone else's garbled OCR layer needs, since
that layer is otherwise taken as the text. A change applies to files indexed
afterwards; `PUT /api/collections/{id}?reindex=true` (the web app's
checkbox) converts every file again, each document replaced as its file is
done.

Every `poll_secs` (or at `POST …/sync`) the server lists the folder and
compares it with the collection's file index: new and changed files are
converted and indexed, a file whose content reappears under another path is
a rename (the document keeps its id and chunks), and a file that is gone
takes its document, chunks and vectors with it. A file that fails to convert
is recorded with its error and retried once it changes (a PDF whose embedder
or store failed keeps its checkpoint and is retried every sync). Files docling cannot
convert are not considered at all. Each document carries its collection
(`collection_id`) and its way back to the source: `source_uri`, the path
under the root (`metadata.path`), size and modification time, and a
`metadata.source_url` link when the source has one. Conversions across all
collections share `RAG_INGEST_CONCURRENCY` slots (default 2), and
`RAG_FOLDER_ROOTS` confines folder collections to the listed trees.

**Settings.** The environment (`.env`) stays the base; `PUT /api/settings`
stores overrides in the database, so they hold after a restart and for the
background watchers:

```bash
curl -s -X PUT -H 'X-Api-Key: dev-key' -H 'Content-Type: application/json' \
  -d '{"llm.base_url": "http://localhost:11434/v1", "llm.model": "qwen2.5"}' \
  http://127.0.0.1:8080/api/settings
```

Settable: `llm.base_url`, `llm.api_key`, `llm.model` (answers, chat,
multi-query, HyDE, rerank), `embed.provider`, `embed.model`,
`embed.base_url`, `embed.api_key` (the embedding model, set independently of
the LLM), `store.database_url`, `store.vector_backend`,
`store.pinecone_api_key`, `store.pinecone_host`, `store.pinecone_namespace`,
`store.mongodb_database` (where the index lives), `google.client_id`,
`google.client_secret` (the Drive OAuth client), `retrieval.mode`,
`retrieval.top_k`; `null` drops an override. They take effect at once.
A key goes only to the address it was configured for: a change of
`llm.base_url`, `embed.base_url` or `store.pinecone_host` while that
provider has a key (stored or from the environment) must give the key in
the same change — `{"llm.base_url": …, "llm.api_key": …}` — or is refused
with a 400; `POST /api/settings/test` follows the same rule.
`POST /api/settings/test` tries a change first — it opens the store (its
tables are created if missing), embeds a sentence or asks the LLM for a word
— and stores nothing.

- A change of embedding model on a non-empty index is refused (409) unless
  `?reindex=true`, which clears the index and rebuilds it from every
  collection — vectors of two models must not share an index.
- **Moving the index** (`store.*`): the new store is opened (a failure
  refuses the change), then — with `?reindex=true` when the current index
  holds anything — every collection is synced into it. The server's own
  state (settings, collections, connections, webhooks) stays in its
  database, `RAG_DATABASE_URL`; the old index is left as it was. So a fresh
  install needs only `RAG_MASTER_KEY` and `RAG_API_KEYS` in its
  environment — SQLite at the default path holds its state — and everything
  else, the store included, is set from the browser. If a stored store no
  longer opens, the server refuses to start and says so; start it once with
  `RAG_RESET_STORE_SETTINGS=1` to drop the `store.*` overrides.
- A stored setting this build cannot run — `embed.provider = onnx` saved by
  a build with `onnx-embed`, say — does not stop the server: it starts on
  the environment's value plus every stored group that still builds, logs a
  warning, and the settings view reports it (`problem`, `"held": true`; the
  web app shows it on top of Settings) until it is changed or reset.
- The server's own database, the embedding dimension, the HTTP address and
  the API keys stay environment-only. Secrets (`*.api_key`,
  `store.database_url`, `google.client_secret`, webhook secrets) are stored
  encrypted under `RAG_MASTER_KEY` and never returned (`"set": true`; the
  database URL is shown with its password masked); storing one without the
  master key is refused.

**Events.** `GET /api/events` is a WebSocket of everything the server does,
one JSON text frame per event (`?collection=` and `?types=document.*`
filter it; the key goes in `?api_key=`, browsers cannot set WebSocket
headers):

```json
{"id": "…", "type": "document.indexed", "ts": "2026-12-11T10:00:00Z",
 "collection_id": "…", "document_id": "…", "uri": "file:///srv/contracts/a.pdf",
 "data": {"path": "a.pdf", "chunks": 42}}
```

Types: `collection.sync_started`, `source.change_detected`,
`document.queued`, `document.started`, `document.progress` (`stage` —
`parsing`, `chunking`, `embedding` —, `pages_done` / `pages_total` for a
PDF, `chunks` / `chunks_total`, `percent`: parsing and embedding weigh half
each, under 100 until `document.indexed`), `document.indexed` (`renamed_from` for a rename, `moved_from` for a file
renamed or moved in place), `document.failed` (`error`), `document.deleted`,
`collection.sync_finished` (counts, seconds, `error`), `settings.changed`,
`connection.created`, `connection.deleted`, `connection.error` (its
credentials were refused — revoked or expired), `connection.restored`,
`source.throttled` (Drive asked to back off: `request`, `wait_ms`).

**Webhooks.** `POST /api/webhooks` `{"url": "https://…", "events":
["document.*"]}` POSTs each matching event to the URL (the answer carries
the signing secret, once). Each delivery is signed: `X-Docling-Signature:
sha256=` + hex HMAC-SHA256 over `"{X-Docling-Timestamp}.{body}"`; verify
it with a constant-time compare and reject old timestamps. A non-2xx answer
is retried with exponential backoff, five attempts in all; the last 50
deliveries of each webhook are kept (`…/deliveries`), and `POST
…/{id}/test` sends one `webhook.test` event now. A delivery:

```http
POST /hooks/docling HTTP/1.1
Content-Type: application/json
X-Docling-Event: document.indexed
X-Docling-Delivery: 0b9f…
X-Docling-Timestamp: 1797072000
X-Docling-Signature: sha256=5c1e…

{"id": "…", "type": "document.indexed", "ts": "2026-12-12T10:00:00Z",
 "collection_id": "…", "document_id": "…", "uri": "gdrive://1AbC…",
 "data": {"path": "contracts/2026/acme.pdf", "chunks": 42}}
```

Verifying it (Python; the same in any language — HMAC-SHA256 over the
timestamp, a dot and the raw body, compared in constant time):

```python
import hashlib, hmac, time

def verify(secret: str, headers, body: bytes, max_age=300) -> bool:
    ts = headers["X-Docling-Timestamp"]
    if abs(time.time() - int(ts)) > max_age:      # a replay
        return False
    mac = hmac.new(secret.encode(), f"{ts}.".encode() + body, hashlib.sha256)
    return hmac.compare_digest("sha256=" + mac.hexdigest(),
                               headers["X-Docling-Signature"])
```

### Google Drive collections

A Drive collection (#1361) watches a folder — its subfolders included — of
a Google account the server holds a **connection** to. Two ways to connect:

- **OAuth, from the browser** (a person's Drive). Create an OAuth client in
  the Google Cloud console (type *Web application*; enable the *Google Drive
  API*; authorized redirect URI `{RAG_PUBLIC_URL}/oauth/callback`), and give
  the server its id and secret — `RAG_GOOGLE_CLIENT_ID` /
  `RAG_GOOGLE_CLIENT_SECRET`, or the `google.client_id` /
  `google.client_secret` settings. `RAG_PUBLIC_URL` is the address the
  browser reaches the server at (default `http://{RAG_HTTP_ADDR}`); the
  settings view shows the redirect URI to register (`read_only.oauth_redirect`).
  Then `GET /api/oauth/google/start?name=Work` answers the consent page's
  URL (`auth_url`); open it, consent, and Google sends the browser back to
  `/oauth/callback`, which stores the connection. The scope is
  `drive.readonly`; the consent asks for offline access, so the server
  keeps a refresh token.
- **A service account** (shared drives, servers without a person to click
  through consent). Share the folder or shared drive with the service
  account's e-mail, then post its JSON key:

  ```bash
  curl -s -H 'X-Api-Key: dev-key' -H 'Content-Type: application/json' \
    -d "{\"name\": \"indexer\", \"service_account\": $(cat key.json)}" \
    http://127.0.0.1:8080/api/connections
  ```

  The key is tried (a token, the account) before it is stored. `"subject":
  "user@example.com"` makes a Workspace service account with domain-wide
  delegation act as that user.

The refresh token or the private key is stored sealed under
`RAG_MASTER_KEY` (connecting is refused without it) and never returned;
`GET /api/connections` lists the connections with their account and state.
Pick the folder with `GET /api/sources/gdrive/{connection}/folders` (My
Drive's folders and the shared drives; `?parent=<id>` for a folder's
subfolders), then create the collection:

```bash
curl -s -H 'X-Api-Key: dev-key' -H 'Content-Type: application/json' \
  -d '{"name": "contracts", "kind": "gdrive", "connection": "<connection id>",
       "root": "<folder id>", "include": ["**/*.pdf", "**/*.docx"],
       "mime_types": ["application/pdf", "application/vnd.google-apps.document"],
       "poll_secs": 300}' \
  http://127.0.0.1:8080/api/collections
```

`root` is a folder id, a shared drive's id, or `root` (all of My Drive);
`mime_types` (optional; `image/*` matches a family) filters by Drive's MIME
type, `include` / `exclude` by the path under the folder.

- **First sync:** the folder tree is listed once, after the change feed's
  cursor was taken, so nothing changed during the listing is missed.
- **Every later sync** reads only Drive's change feed (`changes.list`) from
  the stored cursor and applies it to a copy of the tree the server keeps:
  a request or two per poll, however large the folder. Changes outside the
  folder are ignored; a folder moved in is listed once.
- **Edits** (a new checksum; for Google's own formats a new modification
  time) re-index the file. **Renames and moves** inside the folder keep the
  document and update its path. Files **moved out, trashed or deleted** —
  a trashed folder with all it held — leave the index entirely.
- **Google Docs, Sheets and Slides** are exported as DOCX, XLSX and PPTX
  (Drive caps exports at 10 MB); Forms, Drawings, shortcuts and other
  Google types hold no document and are not listed. Other files are
  downloaded as they are. A file over `RAG_GDRIVE_MAX_FILE_MB` (100) is not
  downloaded; it is recorded as failed with the reason (`…/files`).
- **Each document** links back to Drive: `source_uri` `gdrive://<file id>`,
  `metadata.source_url` its `webViewLink`, plus `metadata.path`,
  `owner`, `mime_type`, `modified_time`.
- **Throttling:** 429 and 403 rate-limit answers (and 5xx) are retried with
  exponential backoff (`Retry-After` honoured, `RAG_GDRIVE_BACKOFF_MS` the
  first wait, six attempts), each wait announced as `source.throttled`; a
  quota still exhausted fails the sync with the reason.
- **Revoked access:** a refresh token Google refuses (`invalid_grant` — the
  user revoked access, or the token expired) fails the sync, marks the
  connection `"state": "error"` with the reason, and is announced as
  `connection.error`; connect again and point the collection at the new
  connection (`PUT /api/collections/{id}` `{"connection": …}`). A connection
  a collection still uses cannot be deleted (409).

## Configuration

All settings come from the environment (or a `.env` file). See
[`.env.example`](../../.env.example) at the repo root for the full list with
defaults. Nothing is required — an empty environment runs SQLite + Ollama.

## CLI

```bash
# create the schema
docling-rag init-db

# ingest a folder of documents (any format docling.rs can convert)
RAG_SOURCE_PATH=./docs docling-rag ingest

# retrieve
docling-rag query "how does hybrid search work?" --mode hybrid -k 5

# retrieve + synthesize an answer (needs an LLM: RAG_LLM_API_KEY or RAG_LLM_BASE_URL)
docling-rag query "how does hybrid search work?" --answer

# sweep chunk sizes / overlaps / modes over a labelled dataset and rank them
docling-rag eval --dataset crates/docling-rag/tests/data/eval_dataset.json

# run an unlabelled QA benchmark through the full RAG+LLM loop (see "eval" below)
docling-rag answers --questions tests/rag/questions.json

# remove incomplete document records left by interrupted ingests
docling-rag prune

# serve the REST API (optionally ingesting first); see "REST API" above
docling-rag serve --ingest --addr 0.0.0.0:8080
```

## Evaluating configurations (`eval`)

`eval` sweeps a matrix of chunk sizes / overlaps × retrieval modes over a
labelled dataset, builds a fresh in-memory index per chunk config with the
**configured embedder** (`RAG_EMBED_PROVIDER` — run with Ollama up for real
numbers, `hash` for a quick offline smoke), and prints the configurations
ranked best-first:

```
| chunk | overlap | mode   | embedder | recall | MRR   | nDCG  | ms/query |
|------:|--------:|--------|----------|-------:|------:|------:|---------:|
| 200   | 0.00    | bm25   | hash:512 | 1.000  | 1.000 | 1.000 | 0.30     |
| 300   | 0.05    | hybrid | hash:512 | 1.000  | 0.800 | 0.852 | 0.48     |
```

- **recall@k** — fraction of the expected evidence found in the top-k
- **MRR** — how high the first relevant chunk ranks (1.0 = always first)
- **nDCG@k** — ranking quality across all relevant hits

Without an LLM the sweep covers the three offline modes
(vector/bm25/hybrid); with a key it also evaluates `multi-query` and `hyde`.

Two ways to provide the dataset:

```bash
# 1. a self-contained file
docling-rag eval --dataset crates/docling-rag/tests/data/eval_dataset.json

# 2. assemble it from the ingested corpus: the .md mirror written by
#    RAG_DOCUMENTS_OUTPUT plus a questions file
docling-rag eval --from-md-dir ./data --questions tests/rag/questions.json \
    --sizes 200,300,500 --overlaps 0,0.05,0.1 --top-k 5   # optional matrix override
```

Dataset / questions format — a retrieved chunk counts as relevant if it
contains any `relevant` substring (case-insensitive; substrings are used
because chunk ids change with every chunking config):

```json
{ "documents": [ { "name": "report", "markdown": "# …" } ],
  "queries":   [ { "query": "default chunk size?", "relevant": ["300 words"] } ] }
```

The questions file is a plain array and also accepts the QA-benchmark shape
`{"text": "…", "kind": "boolean|number|name"}`; entries **without** `relevant`
labels are skipped by `eval` (retrieval scoring needs ground truth) — run those
through `answers` instead:

```bash
# Full RAG + LLM loop against the *ingested store* for unlabelled questions:
# prints each answer with its source count and latency (add --json for machines).
docling-rag answers --questions tests/rag/questions.json --mode hybrid -k 5
```

`answers` needs an LLM and an ingested store; it does not score
correctness (the `{text, kind}` format carries no gold answers) — it automates
running the benchmark so you can review answers and compare latency across
modes.

The two commands round-trip: `answers --json` output is itself a valid
questions file (the `question` field is accepted; `answer`/`ms`/… are ignored).
The intended workflow is to review those answers, add a
`"relevant": ["verbatim snippet from the source document", …]` array to each
entry (the answer text and its `[n]` citations point at the right passages),
and feed the annotated file back to `eval` to score retrieval configurations.

## Maintenance

`docling-rag prune` removes incomplete document records — rows left behind
when an ingest was interrupted (killed mid-run), recognizable by their missing
processing metrics. Ingestion is also self-healing: a document's content hash
is only written after a fully successful ingest, and re-ingesting a source
replaces any stale rows for the same URI.

## Library

```rust
use docling_rag::{RagConfig, Pipeline, RetrievalMode};

# async fn run() -> docling_rag::Result<()> {
let cfg = RagConfig::from_env()?;
let pipeline = Pipeline::from_config(&cfg).await?;
pipeline.ingest_all().await?;
let hits = pipeline.query(RetrievalMode::Hybrid, "how does chunking work?", 5).await?;
# Ok(()) }
```

## Cargo features

`default = ["sqlite", "ollama"]`. Optional: `postgres`, `mongodb` (MongoDB
document store and Atlas Vector Search), `pinecone`, `onnx-embed`,
`remote-sources` (FTP/SFTP), `rabbitmq`, `redis`, `gemini`, `openrouter`,
and the GPU execution providers `cuda` / `tensorrt` / `directml` / `coreml`.

### GPU

`--features cuda` puts the whole ingest-and-search path on the GPU where it
counts: document conversion (the PDF/image ML pipeline — 1.1–4.8× in a
long-lived process such as this one, see `docs/PERFORMANCE.md`) and, when `onnx-embed` is also enabled, the
local embedder's ONNX session — both route through the same `DOCLING_RS_EP`
selection as the rest of the stack, so one switch covers everything and a
build without a usable GPU falls back to CPU per session:

```bash
cargo build --release -p docling-rag --features cuda,onnx-embed
DOCLING_RS_EP=cuda target/release/docling-rag ingest   # pin GPU (or auto/cpu)
```

`docling-rag serve` logs where the models run at start (`ML execution
provider provider=cuda compiled=["cpu", "cuda"]`), and the settings view
says it too (`read_only.ml.execution_provider`; on top of the web app's
Settings): a CUDA build that finds no usable GPU, driver or CUDA/cuDNN
libraries reports `cpu (the CUDA provider did not initialize: …)` instead
of converting on the CPU unnoticed.

HTTP embedders (Ollama/Gemini) are unaffected — their GPU usage is the
serving side's business. Runtime requirements match the CLI's CUDA build:
CUDA 13 + cuDNN 9, glibc ≥ 2.38 for the static ONNX Runtime link.

The default feature set is fully self-contained and offline-testable
(`cargo test -p docling-rag`) using the bundled SQLite store and the
deterministic hashing embedder. The SQLite backend statically compiles the
[sqlite-vec](https://github.com/asg017/sqlite-vec) extension: embeddings live in
a `vec0` virtual table (cosine metric) and `vector_search` is a KNN `MATCH`
query, not a full-table scan. The other backends are real client
implementations that require the corresponding service (Postgres, an AMQP broker,
Redis, an FTP/SSH server, an Ollama/Gemini endpoint, or local ONNX model files) to
exercise end-to-end.

## OCR language (`RAG_OCR_LANG`)

Scanned/image-only PDF pages go through OCR. The default recognition model is
`en_PP-OCRv3` (English — docling-pdf's own default; proper Latin word
spacing). `RAG_OCR_LANG=ch` switches to the multilingual `ch_PP-OCRv3` model
(what docling conformance is measured with) — expect glued words
(`miscellaneousAImodelsplugins`) and I/l confusions on Latin scripts:

```bash
RAG_OCR_LANG=ch docling-rag ingest
```

This maps onto docling-pdf's `DOCLING_RS_OCR_LANG` (explicit
`DOCLING_OCR_REC_ONNX` / `DOCLING_OCR_DICT` env overrides win), so the same
switch works for any docling.rs binary, not just the RAG pipeline. Note: OCR only runs where a page has no
extractable text layer — a born-digital PDF is unaffected by this setting.

## Local embedding model (ONNX)

Build with `--features onnx-embed` and fetch the default model (bge-m3,
1024-d, ~2.3 GB) into the `RAG_EMBED_ONNX_PATH` / `RAG_EMBED_TOKENIZER`
default paths:

```bash
scripts/install/download_dependencies.sh --embed
RAG_EMBED_PROVIDER=onnx docling-rag ingest
```

The embedder adapts to the graph it loads: it feeds only the inputs the model
declares (`token_type_ids` is optional), and uses either an already-pooled
sentence embedding (bge-m3's `dense_vecs`) or a raw encoder's
`last_hidden_state` mean-pooled over the attention mask — L2-normalized either
way. So any sentence-embedding encoder exported to ONNX works; point the two
env vars at it. Same `ort` runtime the PDF pipeline already depends on, and
with `--features cuda` the session runs on the GPU (`DOCLING_RS_EP`).
