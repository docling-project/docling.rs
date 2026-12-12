// Watched collections: their sync state live from the event stream, a
// form with a folder picker (a server directory or a Drive folder), and
// one collection's files.

import { useEffect, useRef, useState } from "preact/hooks";
import { del, get, post, put, type Collection, type Connection, type RagEvent } from "../api";
import { onEvent } from "../events";
import { ago, Badge, Empty, errorText, lines, Spinner, stateTone, toast } from "../ui";
import { FileList } from "./Documents";

type Activity = { stage: string; path?: string; at: number; queued: number; done: number };

export function Collections(props: { id?: string }) {
  const [list, setList] = useState<Collection[] | null>(null);
  const [error, setError] = useState("");
  const [editing, setEditing] = useState<Collection | "new" | null>(null);
  const [activity, setActivity] = useState<Record<string, Activity>>({});
  const refresh = useRef<() => void>(() => undefined);

  refresh.current = () =>
    get<{ collections: Collection[] }>("/api/collections")
      .then((r) => (setList(r.collections), setError("")))
      .catch((e) => setError(errorText(e)));

  useEffect(() => {
    refresh.current();
    let pending: ReturnType<typeof setTimeout> | null = null;
    const soon = () => {
      if (!pending) pending = setTimeout(() => ((pending = null), refresh.current()), 1500);
    };
    const off = onEvent((e: RagEvent) => {
      const cid = e.collection_id;
      if (!cid) return;
      setActivity((a) => {
        const cur = a[cid] ?? { stage: "", at: 0, queued: 0, done: 0 };
        const next = { ...cur, at: Date.now() };
        switch (e.type) {
          case "collection.sync_started":
            return { ...a, [cid]: { stage: "listing the source", at: Date.now(), queued: 0, done: 0 } };
          case "source.change_detected":
            next.stage = `${e.data.added} new, ${e.data.changed} changed, ${e.data.deleted} gone`;
            next.queued = (e.data.added ?? 0) + (e.data.changed ?? 0);
            break;
          case "document.started":
            next.stage = "converting";
            next.path = e.data.path;
            break;
          case "document.progress":
            next.stage = e.data.stage ? `${e.data.stage}${e.data.chunks ? ` · ${e.data.chunks} chunks` : ""}` : next.stage;
            break;
          case "document.indexed":
          case "document.failed":
            next.done += 1;
            next.stage = e.type === "document.failed" ? "failed" : "indexed";
            next.path = e.data.path;
            break;
          case "collection.sync_finished":
            return { ...a, [cid]: { ...next, stage: e.data.error ? `error: ${e.data.error}` : "done", path: undefined } };
          default:
            return a;
        }
        return { ...a, [cid]: next };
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
          const a = activity[c.id];
          const live = a && (c.status.state === "syncing" || Date.now() - a.at < 10000);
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
                <span class="muted">last sync {ago(c.status.last_sync_finished)}</span>
              </div>
              {c.status.last_error && <div class="err small">{c.status.last_error}</div>}
              {live && (
                <div class="activity">
                  <span class="spinner" style={{ width: "10px", height: "10px" }} /> {a.stage}
                  {a.queued > 0 && ` · ${a.done}/${a.queued}`}
                  {a.path && <span class="mono"> · {a.path}</span>}
                </div>
              )}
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
    };
    if (kind === "gdrive") {
      body.connection = connection;
      body.mime_types = lines(mime);
    }
    try {
      const saved = init
        ? await put<Collection>(`/api/collections/${init.id}`, body)
        : await post<Collection>("/api/collections", { ...body, kind });
      toast(init ? "Collection saved" : "Collection created — the first sync starts now");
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
