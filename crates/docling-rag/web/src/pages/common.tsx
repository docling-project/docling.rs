// Pieces the search and chat pages share: the collection selector, the
// mode list, and a hit (a passage with its document and source links).

import { useEffect, useState } from "preact/hooks";
import { get, type Collection, type Hit, type Timings } from "../api";
import { Markdown } from "../ui";

export const MODES = [
  ["hybrid", "Hybrid (vector + keyword)"],
  ["vector", "Vector"],
  ["bm25", "Keyword (BM25)"],
  ["multi-query", "Multi-query (LLM)"],
  ["hyde", "HyDE (LLM)"],
] as const;

export const LLM_MODES = new Set(["multi-query", "hyde"]);

function ms(v: number): string {
  return v >= 1000 ? `${(v / 1000).toFixed(1)} s` : `${v < 10 ? v.toFixed(1) : Math.round(v)} ms`;
}

/** A search's stages: only those that ran. */
export function TimingsView(props: { t?: Timings }) {
  const t = props.t;
  if (!t) return null;
  const parts: [string, string, string][] = [];
  if (t.embed_ms > 0 || t.embed_cached > 0)
    parts.push(["query embedding", t.embed_ms > 0 ? ms(t.embed_ms) : "cached", "embedding the query with the embedding model"]);
  if (t.embed_cached > 0 && t.embed_ms > 0) parts.push(["cached", `${t.embed_cached}×`, "query embeddings answered from the cache"]);
  if (t.vector_ms > 0) parts.push(["vector search", ms(t.vector_ms), "nearest neighbours in the vector index"]);
  if (t.keyword_ms > 0) parts.push(["keyword search", ms(t.keyword_ms), "the full-text index"]);
  if (t.llm_query_ms > 0) parts.push(["LLM query", ms(t.llm_query_ms), "the LLM rewriting or expanding the query (chat follow-up, multi-query, HyDE)"]);
  if (t.rerank_ms > 0) parts.push(["rerank", ms(t.rerank_ms), "the LLM reordering the candidates"]);
  if (t.llm_answer_ms > 0) parts.push(["LLM answer", ms(t.llm_answer_ms), "the LLM writing the answer"]);
  parts.push(["total", ms(t.total_ms), "the whole request on the server"]);
  return (
    <div class="timings">
      {parts.map(([k, v, title]) => (
        <span key={k} title={title}>
          {k} <b>{v}</b>
        </span>
      ))}
    </div>
  );
}

export function useCollections(): Collection[] {
  const [list, setList] = useState<Collection[]>([]);
  useEffect(() => {
    get<{ collections: Collection[] }>("/api/collections")
      .then((r) => setList(r.collections))
      .catch(() => setList([]));
  }, []);
  return list;
}

export function CollectionSelect(props: { value: string; onChange: (v: string) => void; label?: string }) {
  const list = useCollections();
  return (
    <label class="field">
      {props.label ?? "Collection"}
      <select value={props.value} onChange={(e) => props.onChange(e.currentTarget.value)}>
        <option value="">All documents</option>
        {list.map((c) => (
          <option key={c.id} value={c.id}>
            {c.name}
          </option>
        ))}
      </select>
    </label>
  );
}

export function HitView(props: { hit: Hit; n?: number; focus?: boolean; showContext?: boolean }) {
  const { hit } = props;
  const doc = hit.document;
  const [ctx, setCtx] = useState(false);
  return (
    <div class={`hit ${props.focus ? "citation focus" : ""}`} id={props.n ? `hit-${props.n}` : undefined}>
      <div class="meta">
        {props.n !== undefined && <span class="cite">{props.n}</span>}
        <span class="score" title="retrieval score">
          {hit.score.toFixed(3)}
        </span>
        {doc ? (
          <a href={`#/documents/${encodeURIComponent(doc.id)}`}>{doc.title || doc.path || doc.id}</a>
        ) : (
          <span>{hit.chunk.doc_id}</span>
        )}
        {doc?.path && <span class="mono">{doc.path}</span>}
        {doc?.source_url && (
          <a href={doc.source_url} target="_blank" rel="noopener noreferrer">
            open source ↗
          </a>
        )}
        <span>chunk {hit.chunk.ordinal + 1}</span>
        {props.showContext && hit.context && (
          <button class="ghost small" onClick={() => setCtx(!ctx)}>
            {ctx ? "passage only" : "with context"}
          </button>
        )}
      </div>
      <Markdown text={ctx && hit.context ? hit.context : hit.chunk.text} />
    </div>
  );
}
