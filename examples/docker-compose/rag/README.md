# docling-rag with Docker Compose

Three ready setups for `ghcr.io/docling-project/docling-rs-rag` — the RAG
server with its web app, the document-conversion models baked in (#1363).
Each needs a `.env` with two values:

```bash
cp .env.example .env
# RAG_API_KEYS=<a key you choose>   RAG_MASTER_KEY=$(openssl rand -base64 32)
docker compose up -d
```

then open <http://localhost:8080>, enter the API key, and add a collection
(**Collections → New collection**): your documents are mounted read-only at
`/library` (`LIBRARY=` in `.env`, default `./library`).

| Setup | Services | Where the data goes |
|---|---|---|
| [`local/`](local/docker-compose.yml) — a private library | docling-rag, PostgreSQL + pgvector, Ollama (embeddings `bge-m3`, answers `qwen2.5:7b`) | nowhere: documents, index, models and questions stay in the three containers. Ollama pulls its two models once, at the first start (`ollama-models`) |
| [`sqlite/`](sqlite/docker-compose.yml) — one container | docling-rag (SQLite on a volume) | to whatever embedding / LLM endpoint you set — by default an Ollama on the host |
| [`cloud/`](cloud/docker-compose.yml) — managed services | docling-rag, PostgreSQL; Pinecone, an OpenAI-compatible embeddings API, a cloud LLM | chunks to the embedding API, vectors to Pinecone, passages and questions to the LLM |

Everything in `.env` beyond the two keys is a starting point: the web app's
**Settings** page changes the embedding model, the LLM and even the store
(PostgreSQL, MongoDB, Pinecone…) at run time, each with a **Test connection**
first; what you save there is stored (sealed) in the server's database.

- **No outbound traffic** (`local/`): docling-rag itself calls only what it
  is configured to — Postgres and Ollama here; it fetches no remote images
  and no Drive unless you connect one, and the web app's CSP keeps the
  browser on the server's origin. To enforce it, deny egress for the
  `docling-rag` container in your firewall (a Compose `internal` network
  cannot publish the port).
- **GPU**: Ollama — uncomment the `deploy` block in `local/`; document
  conversion — `image: ghcr.io/docling-project/docling-rs-rag-cuda` with
  `gpus: all` (host driver ≥ 580).
- **Google Drive**: set `RAG_GOOGLE_CLIENT_ID` / `RAG_GOOGLE_CLIENT_SECRET`
  (or enter them under Settings) and register
  `${RAG_PUBLIC_URL}/oauth/callback` as the OAuth client's redirect URI;
  then **Connections → Connect Google Drive**. Service accounts need no
  client.
- **Behind a proxy with TLS**: the ports bind to 127.0.0.1; put Caddy or
  nginx in front (`../docker-compose.caddy.yml` shows Caddy) and set
  `RAG_PUBLIC_URL` to the public `https://` address.
- **Backups**: the `rag-data` volume (SQLite) or the Postgres volume, and
  the `RAG_MASTER_KEY` — without it the stored secrets cannot be opened.

More: the [docling-rag README](../../../crates/docling-rag/README.md)
(settings, REST, events and webhooks), [docs/DEPLOYMENT.md](../../../docs/DEPLOYMENT.md#docling-rag),
[docs/SECURITY.md](../../../docs/SECURITY.md).
