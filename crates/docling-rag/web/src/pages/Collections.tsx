// Watched collections: their sync state live from the event stream, a
// form with a folder picker (a server directory or a Drive folder), and
// one collection's files.

import { useEffect, useRef, useState } from "preact/hooks";
import { DEFAULT_CONVERSION, del, get, post, put, type Collection, type Connection, type Conversion, type LiveSync, type Progress, type RagEvent } from "../api";
import { onEvent } from "../events";
import { ago, Badge, Empty, errorText, lines, Spinner, stateTone, toast } from "../ui";
import { FileList } from "./Documents";

export function Collections(props: { id?: string }) {
  const [list, setList] = useState<Collection[] | null>(null);
  const [error, setError] = useState("");
  const [editing, setEditing] = useState<Collection | "new" | null>(null);
  // The syncs running now: the server's state at the last refresh, moved
  // forward by the event stream in between.
  const [live, setLive] = useState<Record<string, LiveSync | undefined>>({});
  const refresh = useRef<() => void>(() => undefined);

  refresh.current = () =>
    get<{ collections: Collection[] }>("/api/collections")
      .then((r) => {
        setList(r.collections);
        setLive(Object.fromEntries(r.collections.map((c) => [c.id, c.live])));
        setError("");
      })
      .catch((e) => setError(errorText(e)));

  useEffect(() => {
    refresh.current();
    let pending: ReturnType<typeof setTimeout> | null = null;
    const soon = () => {
      if (!pending) pending = setTimeout(() => ((pending = null), refresh.current()), 2000);
    };
    const off = onEvent((e: RagEvent) => {
      const cid = e.collection_id;
      if (!cid) return;
      setLive((all) => {
        const cur = all[cid];
        if (e.type === "collection.sync_started")
          return { ...all, [cid]: { started_at: e.ts, queued: 0, done: 0, failed: 0, files: {} } };
        if (e.type === "collection.sync_finished") return { ...all, [cid]: undefined };
        if (!cur) return all;
        const next: LiveSync = { ...cur, files: { ...cur.files } };
        const uri = e.uri ?? "";
        switch (e.type) {
          case "source.change_detected":
            next.queued = (e.data.added ?? 0) + (e.data.changed ?? 0);
            break;
          case "document.started":
            next.files[uri] = { path: e.data.path, started_at: e.ts, progress: { stage: "parsing", chunks: 0, percent: 0 } };
            break;
          case "document.progress":
            if (next.files[uri]) next.files[uri] = { ...next.files[uri], progress: e.data };
            break;
          case "document.indexed":
          case "document.failed":
            if (e.data.moved_from) return all; // a move, not a file of the queue
            delete next.files[uri];
            if (e.type === "document.failed") next.failed += 1;
            else next.done += 1;
            break;
          default:
            return all;
        }
        return { ...all, [cid]: next };
      });
      if (e.type.startsWith("collection.") || e.type === "document.indexed" || e.type === "document.failed" || e.type === "document.deleted")
        soon();
    });
    return () => {
      off();
      if (pending) clearTimeout(pending);
    };
  }, []);

  async function act(c: Collection, what: "sync" | "pause" | "resume" | "delete") {
    try {
      if (what === "delete") {
        if (!confirm(`Delete the collection “${c.name}” and every document indexed from it?`)) return;
        const r = await del<{ documents_removed: number }>(`/api/collections/${c.id}`);
        toast(`Deleted, ${r.documents_removed} documents removed`);
        if (props.id) location.hash = "#/collections";
      } else {
        await post(`/api/collections/${c.id}/${what}`);
        toast(what === "sync" ? "Sync started" : what === "pause" ? "Paused" : "Watching again");
      }
      refresh.current();
    } catch (e) {
      toast(errorText(e), "bad");
    }
  }

  if (editing)
    return (
      <CollectionForm
        initial={editing === "new" ? null : editing}
        onDone={(saved) => {
          setEditing(null);
          refresh.current();
          if (saved) location.hash = `#/collections/${saved.id}`;
        }}
      />
    );

  const shown = props.id ? (list ?? []).filter((c) => c.id === props.id) : list ?? [];
  return (
    <>
      <div class="spread">
        <h1>{props.id ? shown[0]?.name ?? "Collection" : "Collections"}</h1>
        <div class="row center">
          {props.id && <a href="#/collections">← all collections</a>}
          {!props.id && <button onClick={() => setEditing("new")}>New collection</button>}
        </div>
      </div>
      {error && <div class="panel err">{error}</div>}
      {!list ? (
        <Spinner />
      ) : shown.length === 0 ? (
        <Empty>{props.id ? "No such collection." : "No collections yet. A collection watches a folder — on this server or in Google Drive — and keeps it indexed."}</Empty>
      ) : (
        shown.map((c) => {
          const l = live[c.id];
          return (
            <div class="panel" key={c.id}>
              <div class="spread">
                <div>
                  <h2 style={{ margin: 0 }}>
                    <a href={`#/collections/${c.id}`}>{c.name}</a>{" "}
                    <Badge tone={stateTone(c.status.state || (c.enabled ? "idle" : "paused"))}>{c.status.state || "new"}</Badge>{" "}
                    <Badge>{c.kind === "gdrive" ? "Google Drive" : "folder"}</Badge>
                  </h2>
                  <div class="mono muted">{c.root}</div>
                </div>
                <div class="row center">
                  <button class="small" onClick={() => act(c, "sync")}>
                    Sync now
                  </button>
                  {c.enabled ? (
                    <button class="ghost small" onClick={() => act(c, "pause")}>
                      Pause
                    </button>
                  ) : (
                    <button class="ghost small" onClick={() => act(c, "resume")}>
                      Resume
                    </button>
                  )}
                  <button class="ghost small" onClick={() => setEditing(c)}>
                    Edit
                  </button>
                  <button class="danger small" onClick={() => act(c, "delete")}>
                    Delete
                  </button>
                </div>
              </div>
              <div class="row center small" style={{ marginTop: "8px", gap: "18px" }}>
                <span>
                  <b>{c.status.files.toLocaleString()}</b> files
                </span>
                <span>
                  <b>{c.status.indexed.toLocaleString()}</b> indexed
                </span>
                <span class={c.status.failed ? "err" : ""}>
                  <b>{c.status.failed.toLocaleString()}</b> failed
                </span>
                <span class="muted">every {c.poll_secs}s</span>
                {conversionSummary(c.conversion) && <span class="muted">{conversionSummary(c.conversion)}</span>}
                <span class="muted">last sync {ago(c.status.last_sync_finished)}</span>
              </div>
              {/* The error is the last finished sync's: a running one supersedes it. */}
              {c.status.last_error && !l && <div class="err small">Last sync failed: {c.status.last_error}</div>}
              {l && <LiveView live={l} />}
            </div>
          );
        })
      )}
      {props.id && shown[0] && (
        <>
          <h3>Files</h3>
          <FileList collection={props.id} />
        </>
      )}
    </>
  );
}

function CollectionForm(props: { initial: Collection | null; onDone: (saved?: Collection) => void }) {
  const init = props.initial;
  const [name, setName] = useState(init?.name ?? "");
  const [kind, setKind] = useState<"folder" | "gdrive">(init?.kind ?? "folder");
  const [root, setRoot] = useState(init?.root ?? "");
  const [connection, setConnection] = useState(init?.connection ?? "");
  const [include, setInclude] = useState((init?.include ?? []).join("\n"));
  const [exclude, setExclude] = useState((init?.exclude ?? []).join("\n"));
  const [mime, setMime] = useState((init?.mime_types ?? []).join("\n"));
  const [poll, setPoll] = useState(init?.poll_secs ?? 300);
  const [enabled, setEnabled] = useState(init?.enabled ?? true);
  const initialConversion = { ...DEFAULT_CONVERSION, ...init?.conversion };
  const [conversion, setConversion] = useState<Conversion>(initialConversion);
  const conversionChanged = JSON.stringify(conversion) !== JSON.stringify(initialConversion);
  const [reindex, setReindex] = useState(true);
  const [connections, setConnections] = useState<Connection[]>([]);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    get<{ connections: Connection[] }>("/api/connections").then((r) => {
      setConnections(r.connections);
      if (!connection && r.connections[0]) setConnection(r.connections[0].id);
    });
  }, []);

  async function save(e: Event) {
    e.preventDefault();
    setBusy(true);
    setError("");
    const body: Record<string, unknown> = {
      name,
      root,
      include: lines(include),
      exclude: lines(exclude),
      poll_secs: poll,
      enabled,
      conversion,
    };
    if (kind === "gdrive") {
      body.connection = connection;
      body.mime_types = lines(mime);
    }
    try {
      const again = !!init && conversionChanged && reindex;
      const saved = init
        ? await put<Collection>(`/api/collections/${init.id}`, body, again ? { reindex: true } : undefined)
        : await post<Collection>("/api/collections", { ...body, kind });
      toast(init ? (again ? "Saved — every file is converted again" : "Collection saved") : "Collection created — the first sync starts now");
      const warning = (saved as Collection & { warning?: string }).warning;
      if (warning) toast(warning, "bad");
      props.onDone(saved);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      <h1>{init ? `Edit ${init.name}` : "New collection"}</h1>
      <form class="panel stack" onSubmit={save}>
        <div class="row">
          <label class="field grow">
            Name
            <input value={name} onInput={(e) => setName(e.currentTarget.value)} placeholder="defaults to the folder's name" />
          </label>
          <label class="field">
            Source
            <select value={kind} disabled={!!init} onChange={(e) => (setKind(e.currentTarget.value as "folder" | "gdrive"), setRoot(""))}>
              <option value="folder">Folder on the server</option>
              <option value="gdrive">Google Drive</option>
            </select>
          </label>
          {kind === "gdrive" && (
            <label class="field">
              Connection
              <select value={connection} onChange={(e) => (setConnection(e.currentTarget.value), setRoot(""))}>
                {connections.length === 0 && <option value="">— connect an account first —</option>}
                {connections.map((c) => (
                  <option key={c.id} value={c.id}>
                    {c.name} {c.account ? `(${c.account})` : ""}
                  </option>
                ))}
              </select>
            </label>
          )}
        </div>
        <div>
          <div class="field small muted">Folder</div>
          <div class="row center">
            <input class="grow mono" value={root} onInput={(e) => setRoot(e.currentTarget.value)}
              placeholder={kind === "gdrive" ? "Drive folder id (pick below)" : "/srv/library (pick below)"} />
          </div>
          {kind === "folder" ? (
            <FolderPicker key="folder" load={(p) => loadDirs(p)} onPick={setRoot} picked={root} />
          ) : connection ? (
            <FolderPicker key={connection} load={(p) => loadDrive(connection, p)} onPick={setRoot} picked={root} rootLabel="My Drive & shared drives" topPick={{ id: "root", name: "My Drive (everything)" }} />
          ) : (
            <p class="muted small">
              No Google account yet: <a href="#/connections">connect one</a>.
            </p>
          )}
        </div>
        <div class="row">
          <label class="field grow">
            Include (globs, one per line; empty = every file)
            <textarea value={include} onInput={(e) => setInclude(e.currentTarget.value)} placeholder={"**/*.pdf\n**/*.docx"} />
          </label>
          <label class="field grow">
            Exclude
            <textarea value={exclude} onInput={(e) => setExclude(e.currentTarget.value)} placeholder={"drafts/**"} />
          </label>
          {kind === "gdrive" && (
            <label class="field grow">
              MIME types (empty = all)
              <textarea value={mime} onInput={(e) => setMime(e.currentTarget.value)} placeholder={"application/pdf\napplication/vnd.google-apps.document"} />
            </label>
          )}
        </div>
        <div class="row">
          <label class="field">
            Poll every (seconds)
            <input type="number" min={10} value={poll} onInput={(e) => setPoll(Number(e.currentTarget.value) || 300)} style={{ width: "120px" }} />
          </label>
          <label class="check">
            <input type="checkbox" checked={enabled} onChange={(e) => setEnabled(e.currentTarget.checked)} />
            Watching (unchecked: paused)
          </label>
        </div>
        <ConversionFields value={conversion} onChange={setConversion} />
        {init && conversionChanged && (
          <label class="check">
            <input type="checkbox" checked={reindex} onChange={(e) => setReindex(e.currentTarget.checked)} />
            Convert the files already indexed again with these settings (unchecked: only new and changed files use them)
          </label>
        )}
        {error && <div class="err">{error}</div>}
        <div class="row">
          <button type="submit" disabled={busy || !root.trim() || (kind === "gdrive" && !connection)}>
            {init ? "Save" : "Create and sync"}
          </button>
          <button type="button" class="ghost" onClick={() => props.onDone()}>
            Cancel
          </button>
        </div>
      </form>
    </>
  );
}

/** The non-default conversion switches, for the collection's card. */
function conversionSummary(c?: Conversion): string {
  if (!c) return "";
  const parts: string[] = [];
  const langs: Record<string, string> = { en: "English", ch: "Chinese + Latin", cyrillic: "Russian + English", "cyrillic-old": "Cyrillic (old orthography)" };
  if (c.ocr_lang) parts.push(`OCR ${langs[c.ocr_lang] ?? c.ocr_lang}`);
  if (c.force_ocr) parts.push("force OCR");
  else if (!c.pdf_structure) parts.push("text layer only");
  if (!c.table_former) parts.push("no TableFormer");
  return parts.join(" · ");
}

/** The collection's PDF / OCR switches — the same four as the WASM demo's. */
function ConversionFields(props: { value: Conversion; onChange: (c: Conversion) => void }) {
  const c = props.value;
  const set = (patch: Partial<Conversion>) => props.onChange({ ...c, ...patch });
  return (
    <div>
      <div class="field small muted">PDF &amp; image conversion</div>
      <div class="row center">
        <label class="field" title="Recognition model for scanned pages and images.">
          OCR language
          <select value={c.ocr_lang} onChange={(e) => set({ ocr_lang: e.currentTarget.value })}>
            <option value="">Server default</option>
            <option value="en">English</option>
            <option value="cyrillic">Russian + English (Tesseract)</option>
            <option value="cyrillic-old">Cyrillic, old orthography / Ukrainian / Belarusian (Tesseract)</option>
            <option value="ch">Chinese + Latin</option>
          </select>
        </label>
        <label
          class="check"
          title="Recover table structure with TableFormer. Off: the geometric reconstruction alone — faster, weaker on complex tables."
        >
          <input type="checkbox" checked={c.table_former} onChange={(e) => set({ table_former: e.currentTarget.checked })} />
          TableFormer tables
        </label>
        <label
          class="check"
          title="For PDFs that carry a text layer: run the layout model too, so headings, tables and pictures come out instead of flat paragraphs. Off: the text layer alone — far faster; scanned PDFs still get the full pipeline."
        >
          <input type="checkbox" checked={c.pdf_structure} disabled={c.force_ocr} onChange={(e) => set({ pdf_structure: e.currentTarget.checked })} />
          PDF structure
        </label>
        <label
          class="check"
          title="OCR every PDF page from its rendered image, ignoring any embedded text layer — for text layers that exist but lie (broken encodings, scanned forms with a few typed-in fields). Much slower."
        >
          <input type="checkbox" checked={c.force_ocr} onChange={(e) => set({ force_ocr: e.currentTarget.checked })} />
          Force OCR
        </label>
      </div>
      {c.ocr_lang === "cyrillic" && (
        <p class="small muted">
          Read by Tesseract (<span class="mono">rus+eng</span>): the docling-rag images include it; elsewhere install <span class="mono">tesseract-ocr</span> and{" "}
          <span class="mono">tesseract-ocr-rus</span>.
        </p>
      )}
      {c.ocr_lang === "cyrillic-old" && (
        <p class="small muted">
          Tesseract's Cyrillic script model: every Cyrillic language and the pre-1918 <span class="mono">і</span>; no model knows{" "}
          <span class="mono">ѣ</span>, which comes out as <span class="mono">ћ</span>/<span class="mono">ъ</span>. Outside the images: <span class="mono">tesseract-ocr-script-cyrl</span>.
        </p>
      )}
      {(c.ocr_lang === "cyrillic" || c.ocr_lang === "cyrillic-old") && !c.force_ocr && (
        <p class="small muted">
          A scan that already carries someone else's OCR text (garbled, letters missing) is read from that text — tick <b>Force OCR</b> to read the page images instead.
        </p>
      )}
    </div>
  );
}

type Dir = { id: string; name: string; hint?: string };
type DirPage = { here: Dir | null; parent: Dir | null; dirs: Dir[] };

async function loadDirs(path: Dir | null): Promise<DirPage> {
  const r = await get<{ path: string | null; parent: string | null; dirs: { name: string; path: string }[] }>(
    "/api/sources/folder/dirs",
    { path: path?.id },
  );
  return {
    here: r.path ? { id: r.path, name: r.path } : null,
    parent: r.parent ? { id: r.parent, name: r.parent } : null,
    dirs: r.dirs.map((d) => ({ id: d.path, name: d.name })),
  };
}

async function loadDrive(connection: string, folder: Dir | null): Promise<DirPage> {
  const r = await get<{ folders: { id: string; name: string; kind: string }[] }>(
    `/api/sources/gdrive/${connection}/folders`,
    { parent: folder?.id },
  );
  return {
    here: folder,
    parent: null,
    dirs: r.folders.map((f) => ({ id: f.id, name: f.name, hint: f.kind === "shared_drive" ? "shared drive" : undefined })),
  };
}

function FolderPicker(props: {
  load: (d: Dir | null) => Promise<DirPage>;
  onPick: (id: string) => void;
  picked: string;
  rootLabel?: string;
  topPick?: Dir;
}) {
  // The trail of folders opened from the top (Drive has no parent links
  // to climb; the server's folders do, but a trail works for both).
  const [trail, setTrail] = useState<Dir[]>([]);
  const [page, setPage] = useState<DirPage | null>(null);
  const [error, setError] = useState("");
  const here = trail[trail.length - 1] ?? null;
  useEffect(() => {
    setPage(null);
    props
      .load(here)
      .then((p) => (setPage(p), setError("")))
      .catch((e) => setError(errorText(e)));
  }, [here?.id]);
  return (
    <div style={{ marginTop: "8px" }}>
      <div class="crumbs">
        <button type="button" class="ghost small" onClick={() => setTrail([])}>
          {props.rootLabel ?? "Top"}
        </button>
        {trail.map((d, i) => (
          <span key={d.id}>
            ›{" "}
            <button type="button" class="ghost small" onClick={() => setTrail(trail.slice(0, i + 1))}>
              {d.name}
            </button>
          </span>
        ))}
        {here && (
          <button type="button" class="small" onClick={() => props.onPick(here.id)} disabled={props.picked === here.id}>
            {props.picked === here.id ? "selected" : "Use this folder"}
          </button>
        )}
        {!here && props.topPick && (
          <button type="button" class="ghost small" onClick={() => props.onPick(props.topPick!.id)}>
            {props.topPick.name}
          </button>
        )}
      </div>
      {error && <div class="err small">{error}</div>}
      <div class="tree">
        {!page ? (
          <div>
            <Spinner />
          </div>
        ) : page.dirs.length === 0 ? (
          <div class="muted">no subfolders</div>
        ) : (
          page.dirs.map((d) => (
            <div key={d.id} onClick={() => setTrail([...trail, d])} title={d.id}>
              📁 {d.name} {d.hint && <Badge>{d.hint}</Badge>}
            </div>
          ))
        )}
      </div>
    </div>
  );
}

const STAGES: Record<string, string> = { parsing: "parsing", chunking: "chunking", embedding: "embedding" };

function Bar(props: { percent: number; tone?: "ok" | "bad" }) {
  return (
    <div class="bar">
      <div class={`fill ${props.tone ?? ""}`} style={{ width: `${Math.max(0, Math.min(100, props.percent))}%` }} />
    </div>
  );
}

function progressText(p: Progress): string {
  const parts: string[] = [];
  if (p.pages_total) parts.push(`page ${p.pages_done ?? 0}/${p.pages_total}`);
  if (p.stage !== "parsing" || p.chunks) parts.push(`${p.chunks}${p.chunks_total !== undefined ? `/${p.chunks_total}` : ""} chunks`);
  return parts.join(" · ");
}

/** A sync in progress: the queue as a whole, then each file being
 *  converted with its stage and percentage. */
function LiveView(props: { live: LiveSync }) {
  const { live } = props;
  const files = Object.entries(live.files);
  const finished = live.done + live.failed;
  const inFlight = files.reduce((s, [, f]) => s + f.progress.percent / 100, 0);
  const overall = live.queued ? ((finished + inFlight) / live.queued) * 100 : 0;
  return (
    <div class="live">
      <div class="spread small">
        <span>
          <span class="spinner" style={{ width: "10px", height: "10px" }} />{" "}
          {live.queued === 0 ? "listing the source…" : `${finished.toLocaleString()} of ${live.queued.toLocaleString()} files`}
          {live.failed > 0 && <span class="err"> · {live.failed} failed</span>}
        </span>
        {live.queued > 0 && <b>{Math.floor(overall)}%</b>}
      </div>
      {live.queued > 0 && <Bar percent={overall} />}
      {files.map(([uri, f]) => (
        <div class="live-file" key={uri}>
          <div class="spread small">
            {f.progress.doc_id ? (
              <a class="mono wrap" href={`#/documents/${encodeURIComponent(f.progress.doc_id)}`} title="open — the content converted so far">
                {f.path}
              </a>
            ) : (
              <span class="mono wrap">{f.path}</span>
            )}
            <span>
              <Badge tone="accent">{STAGES[f.progress.stage] ?? f.progress.stage}</Badge> <b>{f.progress.percent}%</b>
            </span>
          </div>
          <Bar percent={f.progress.percent} />
          <div class="muted small">{progressText(f.progress)}</div>
        </div>
      ))}
    </div>
  );
}
