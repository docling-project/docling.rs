// The document browser: a page of documents at a time (the server filters
// and counts, so 100k+ documents page as fast as 100), the files that did
// not index, and one document rendered from its Markdown.

import { useEffect, useState } from "preact/hooks";
import { del, get, markdown, upload, type Doc, type FileEntry, type Progress } from "../api";
import { onEvent } from "../events";
import { ago, Badge, Empty, errorText, Markdown, Pager, Spinner, toast, useDebounced } from "../ui";
import { CollectionSelect, useCollections } from "./common";

const LIMIT = 50;

export function Documents(props: { id?: string }) {
  if (props.id) return <DocumentView id={props.id} />;
  const [tab, setTab] = useState<"docs" | "failed">("docs");
  const [reload, setReload] = useState(0);
  return (
    <>
      <div class="spread">
        <h1>Documents</h1>
        <Upload onDone={() => setReload(reload + 1)} />
      </div>
      <div class="tabs">
        <button class={tab === "docs" ? "active" : ""} onClick={() => setTab("docs")}>
          Indexed
        </button>
        <button class={tab === "failed" ? "active" : ""} onClick={() => setTab("failed")}>
          Failed files
        </button>
      </div>
      {tab === "docs" ? <DocumentList key={reload} /> : <FailedFiles />}
    </>
  );
}

/** One-off documents outside any collection: converted, chunked and
 *  embedded like a watched file, with docling's optional enrichments. */
function Upload(props: { onDone: () => void }) {
  const [open, setOpen] = useState(false);
  const [flags, setFlags] = useState({ enrich_pictures: false, enrich_code: false, enrich_formulas: false });
  const [busy, setBusy] = useState("");
  async function send(files: FileList | null) {
    if (!files) return;
    for (const f of Array.from(files)) {
      setBusy(f.name);
      try {
        const r = await upload(f, flags);
        toast(r.outcome === "skipped" ? `${f.name}: already indexed` : `${f.name}: ${r.chunks ?? ""} chunks indexed`);
      } catch (e) {
        toast(`${f.name}: ${errorText(e)}`, "bad");
      }
    }
    setBusy("");
    props.onDone();
  }
  if (!open)
    return (
      <button class="ghost" onClick={() => setOpen(true)}>
        Upload…
      </button>
    );
  return (
    <div class="panel row center" style={{ margin: 0 }}>
      <input type="file" multiple disabled={!!busy} onChange={(e) => send(e.currentTarget.files)} />
      {(["enrich_pictures", "enrich_code", "enrich_formulas"] as const).map((k) => (
        <label class="check" key={k} title="needs its model files (download_dependencies.sh)" style={{ paddingBottom: 0 }}>
          <input type="checkbox" checked={flags[k]} onChange={(e) => setFlags({ ...flags, [k]: e.currentTarget.checked })} />
          {k.replace("enrich_", "")}
        </label>
      ))}
      {busy ? <span class="muted small"><Spinner /> {busy}</span> : <button class="ghost small" onClick={() => setOpen(false)}>Close</button>}
    </div>
  );
}

function DocumentList() {
  const collections = useCollections();
  const names = Object.fromEntries(collections.map((c) => [c.id, c.name]));
  const [f, setF] = useState({ collection: "", folder: "", ext: "", since: "", until: "", q: "" });
  const filter = useDebounced(f, 300);
  const [offset, setOffset] = useState(0);
  const [page, setPage] = useState<{ documents: Doc[]; total: number } | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  useEffect(() => setOffset(0), [filter]);
  useEffect(() => {
    let live = true;
    setBusy(true);
    get<{ documents: Doc[]; total: number }>("/api/documents", { ...filter, offset, limit: LIMIT })
      .then((r) => live && (setPage(r), setError("")))
      .catch((e) => live && setError(errorText(e)))
      .finally(() => live && setBusy(false));
    return () => {
      live = false;
    };
  }, [filter, offset]);

  const set = (k: keyof typeof f) => (e: Event) => setF({ ...f, [k]: (e.currentTarget as HTMLInputElement).value });
  return (
    <>
      <div class="panel row">
        <CollectionSelect value={f.collection} onChange={(v) => setF({ ...f, collection: v })} />
        <label class="field grow">
          Title or path contains
          <input value={f.q} onInput={set("q")} placeholder="search titles and paths" />
        </label>
        <label class="field">
          Folder
          <input value={f.folder} onInput={set("folder")} placeholder="reports/2026" />
        </label>
        <label class="field">
          Type
          <input value={f.ext} onInput={set("ext")} placeholder="pdf" style={{ width: "80px" }} />
        </label>
        <label class="field">
          Indexed from
          <input type="date" value={f.since} onInput={set("since")} />
        </label>
        <label class="field">
          until
          <input type="date" value={f.until} onInput={set("until")} />
        </label>
      </div>
      <div class="panel">
        {error && <div class="err">{error}</div>}
        {!page ? (
          <Spinner />
        ) : page.documents.length === 0 ? (
          <Empty>No documents match.</Empty>
        ) : (
          <table>
            <thead>
              <tr>
                <th>Title</th>
                <th>Path</th>
                <th>Collection</th>
                <th>Indexed</th>
              </tr>
            </thead>
            <tbody style={{ opacity: busy ? 0.6 : 1 }}>
              {page.documents.map((d) => (
                <tr key={d.id} class="click" onClick={() => (location.hash = `#/documents/${encodeURIComponent(d.id)}`)}>
                  <td class="wrap">
                    {d.title}{" "}
                    {d.hash?.startsWith("pending:") && (
                      <Badge tone="accent" title="being converted and embedded — see Collections for its progress">
                        indexing…
                      </Badge>
                    )}
                  </td>
                  <td class="wrap mono">{d.metadata?.path ?? d.source_uri.replace(/^[a-z]+:\/\/\/?/, "/")}</td>
                  <td>{d.collection_id ? names[d.collection_id] ?? <span class="muted">—</span> : <span class="muted">upload</span>}</td>
                  <td class="muted" title={d.created_at}>
                    {ago(d.created_at)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
        {page && <Pager offset={offset} limit={LIMIT} total={page.total} onPage={setOffset} />}
      </div>
    </>
  );
}

export function FileList(props: { collection?: string; status?: string }) {
  const [status, setStatus] = useState(props.status ?? "");
  const [q, setQ] = useState("");
  const dq = useDebounced(q, 300);
  const [offset, setOffset] = useState(0);
  const [page, setPage] = useState<{ files: FileEntry[]; total: number } | null>(null);
  const [error, setError] = useState("");
  useEffect(() => setOffset(0), [status, dq]);
  useEffect(() => {
    get<{ files: FileEntry[]; total: number }>("/api/files", {
      collection: props.collection,
      status,
      q: dq,
      offset,
      limit: LIMIT,
    })
      .then((r) => (setPage(r), setError("")))
      .catch((e) => setError(errorText(e)));
  }, [props.collection, status, dq, offset]);
  return (
    <div class="panel">
      <div class="row">
        {props.status === undefined && (
          <label class="field">
            Status
            <select value={status} onChange={(e) => setStatus(e.currentTarget.value)}>
              <option value="">all</option>
              <option value="indexed">indexed</option>
              <option value="failed">failed</option>
            </select>
          </label>
        )}
        <label class="field grow">
          Path or error contains
          <input value={q} onInput={(e) => setQ(e.currentTarget.value)} />
        </label>
      </div>
      {error && <div class="err">{error}</div>}
      {!page ? (
        <Spinner />
      ) : page.files.length === 0 ? (
        <Empty>No files.</Empty>
      ) : (
        <table>
          <thead>
            <tr>
              <th>Path</th>
              {!props.collection && <th>Collection</th>}
              <th>Status</th>
              <th>Error</th>
            </tr>
          </thead>
          <tbody>
            {page.files.map((f) => (
              <tr key={f.uri}>
                <td class="wrap mono">
                  {f.doc_id ? <a href={`#/documents/${encodeURIComponent(f.doc_id)}`}>{f.rel_path}</a> : f.rel_path}
                </td>
                {!props.collection && (
                  <td>
                    <a href={`#/collections/${f.collection_id}`}>{f.collection}</a>
                  </td>
                )}
                <td>
                  <Badge tone={f.status === "indexed" ? "ok" : "bad"}>{f.status}</Badge>
                </td>
                <td class="wrap small err">{f.error}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      {page && <Pager offset={offset} limit={LIMIT} total={page.total} onPage={setOffset} />}
    </div>
  );
}

function FailedFiles() {
  return (
    <>
      <p class="muted small">
        Files a collection could not convert, with the reason. Each is retried once it changes at its source.
      </p>
      <FileList status="failed" />
    </>
  );
}

/** A time as stored: unix seconds (a folder's mtime) or RFC 3339. */
function when(v: unknown): string | undefined {
  if (v === undefined || v === null || v === "") return undefined;
  const d = typeof v === "number" ? new Date(v * 1000) : new Date(String(v));
  return Number.isNaN(d.getTime()) ? String(v) : d.toLocaleString();
}

function DocumentView(props: { id: string }) {
  const collections = useCollections();
  const [doc, setDoc] = useState<(Doc & { live?: { progress: Progress }; processing?: boolean; chunks?: number }) | null>(null);
  const [md, setMd] = useState<{ text: string; partial: boolean } | null | undefined>(undefined);
  const [error, setError] = useState("");
  const [raw, setRaw] = useState(false);
  const [live, setLive] = useState<Progress | null>(null);
  const [tick, setTick] = useState(0);

  useEffect(() => {
    setDoc(null);
    setMd(undefined);
    setLive(null);
  }, [props.id]);
  useEffect(() => {
    get<Doc & { live?: { progress: Progress }; processing?: boolean }>(`/api/documents/${encodeURIComponent(props.id)}`)
      .then((d) => {
        setDoc(d);
        setLive(d.live?.progress ?? null);
      })
      .catch((e) => setError(errorText(e)));
    markdown(props.id)
      .then(setMd)
      .catch(() => setMd(null));
  }, [props.id, tick]);
  // While it converts: progress from the event stream, the content again
  // every few seconds, everything once more when it is indexed.
  const converting = !!(doc?.processing || live);
  useEffect(() => {
    if (!converting) return;
    const t = setInterval(() => setTick((n) => n + 1), 4000);
    const off = onEvent((e) => {
      if (!doc || e.uri !== doc.source_uri) return;
      if (e.type === "document.progress") setLive(e.data);
      if (e.type === "document.indexed" || e.type === "document.failed") {
        setLive(null);
        setTick((n) => n + 1);
      }
    });
    return () => {
      clearInterval(t);
      off();
    };
  }, [converting, doc?.source_uri]);

  async function remove() {
    if (!doc || !confirm(`Delete “${doc.title}” and its chunks from the index? A watched file is indexed again when it changes.`)) return;
    try {
      await del(`/api/documents/${encodeURIComponent(doc.id)}`);
      toast("Document deleted");
      location.hash = "#/documents";
    } catch (e) {
      toast(errorText(e), "bad");
    }
  }

  if (error) return <div class="panel err">{error}</div>;
  if (!doc) return <Spinner />;
  const stageText = (p: Progress) =>
    [p.pages_total ? `page ${p.pages_done ?? 0}/${p.pages_total}` : "", p.stage !== "parsing" || p.chunks ? `${p.chunks}${p.chunks_total !== undefined ? `/${p.chunks_total}` : ""} chunks` : ""]
      .filter(Boolean)
      .join(" · ");
  const m = doc.metadata ?? {};
  const facts: [string, unknown][] = [
    ["Path", m.path],
    ["Source", doc.source_uri],
    ["Type", m.mime_type],
    ["Owner", m.owner],
    ["Modified", when(m.modified_time ?? m.modified)],
    ["Size", m.size ? `${Number(m.size).toLocaleString()} bytes` : undefined],
    ["Pages", m.metrics?.pages],
    ["Chunks", m.metrics?.chunks],
    ["Indexed", when(doc.created_at)],
    ["Collection", doc.collection_id],
    ["Id", doc.id],
  ];
  return (
    <>
      <div class="spread">
        <h1>{doc.title}</h1>
        <div class="row center">
          <a href="#/documents">← all documents</a>
          {m.source_url && (
            <a href={m.source_url} target="_blank" rel="noopener noreferrer">
              open source ↗
            </a>
          )}
          <button class="danger" onClick={remove}>
            Delete
          </button>
        </div>
      </div>
      {converting && (
        <div class="panel live">
          <div class="spread small">
            <span>
              <span class="spinner" style={{ width: "10px", height: "10px" }} /> Indexing —{" "}
              <Badge tone="accent">{live?.stage ?? "starting"}</Badge> {live && stageText(live)}
            </span>
            <b>{live?.percent ?? 0}%</b>
          </div>
          <div class="bar">
            <div class="fill" style={{ width: `${live?.percent ?? 0}%` }} />
          </div>
          <div class="muted small">
            The passages stored so far are already searchable; the content below is what has been converted so far.
          </div>
        </div>
      )}
      <div class="panel">
        <dl class="kv">
          {facts
            .filter(([, v]) => v !== undefined && v !== null && v !== "")
            .map(([k, v]) => [
              <dt key={`${k}-k`}>{k}</dt>,
              <dd key={`${k}-v`} class={k === "Id" || k === "Source" ? "mono" : ""}>
                {k === "Collection" ? (
                  <a href={`#/collections/${v}`}>{collections.find((c) => c.id === v)?.name ?? String(v)}</a>
                ) : (
                  String(v)
                )}
              </dd>,
            ])}
        </dl>
      </div>
      <div class="panel">
        <div class="spread">
          <h2>Content</h2>
          <button class="ghost small" onClick={() => setRaw(!raw)}>
            {raw ? "rendered" : "Markdown source"}
          </button>
        </div>
        {md === undefined ? (
          <Spinner />
        ) : md === null || (!md.text && !converting) ? (
          <Empty>No parsed Markdown stored for this document.</Empty>
        ) : !md.text ? (
          <Empty>Converting the first pages…</Empty>
        ) : (
          <>
            {md.partial && <div class="muted small">Partial — the document is still converting.</div>}
            {raw ? <pre style={{ whiteSpace: "pre-wrap" }}>{md.text}</pre> : <Markdown text={md.text} />}
          </>
        )}
      </div>
    </>
  );
}
