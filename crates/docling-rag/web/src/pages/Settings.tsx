// The server's settings, grouped: each shows where its value comes from
// (env / stored / default); secrets are write-only; a group can be tried
// ("Test") before it is saved. Webhooks below.

import { useEffect, useState } from "preact/hooks";
import { ApiError, del, get, post, put, type Setting, type SettingsView } from "../api";
import { ago, Badge, Empty, errorText, lines, Spinner, stateTone, toast } from "../ui";

const GROUPS: { prefix: string; title: string; test?: "store" | "embed" | "llm"; note?: string }[] = [
  {
    prefix: "store.",
    title: "Document store & vector index",
    test: "store",
    note: "Where documents, chunks and vectors live. Moving them opens the new store and rebuilds the index there from every collection; the server's own state stays in its database.",
  },
  { prefix: "embed.", title: "Embedding model", test: "embed", note: "Changing the model rebuilds the index (vectors of two models do not mix)." },
  { prefix: "llm.", title: "LLM (answers, chat, multi-query, HyDE, rerank)", test: "llm" },
  { prefix: "google.", title: "Google Drive (OAuth client)" },
  {
    prefix: "ingest.",
    title: "PDF conversion",
    note: "A PDF is converted a window of pages at a time; after each window its chunks are stored with a checkpoint, so a restart resumes the document there. The pages of a window convert in parallel on the page workers.",
  },
  { prefix: "retrieval.", title: "Search defaults" },
];

export function Settings() {
  const [view, setView] = useState<SettingsView | null>(null);
  const [error, setError] = useState("");
  const load = () =>
    get<SettingsView>("/api/settings")
      .then((v) => (setView(v), setError("")))
      .catch((e) => setError(errorText(e)));
  useEffect(() => {
    load();
  }, []);
  if (error) return <div class="panel err">{error}</div>;
  if (!view) return <Spinner />;
  return (
    <>
      <h1>Settings</h1>
      <p class="muted small">
        The environment (<code>.env</code>) is the base; what you save here is stored in the server's database and
        overrides it. Secrets are stored sealed under <code>RAG_MASTER_KEY</code> and never shown again.
      </p>
      {typeof view.read_only["ml.execution_provider"] === "string" && (
        <div class="panel small">
          Document conversion and the local embedder run on{" "}
          <Badge tone={String(view.read_only["ml.execution_provider"]).startsWith("cpu") ? "muted" : "ok"}>
            {String(view.read_only["ml.execution_provider"])}
          </Badge>
          <span class="muted"> · this build can use: {String(view.read_only["ml.compiled_providers"] ?? "cpu")}</span>
          {String(view.read_only["ml.compiled_providers"] ?? "") === "cpu" && (
            <div class="muted">
              For an NVIDIA GPU, build with <code>--features cuda,onnx-embed</code> (CUDA 13, cuDNN 9) or use the{" "}
              <code>docling-rs-rag-cuda</code> image.
            </div>
          )}
        </div>
      )}
      {view.problem && (
        <div class="panel err">
          <b>Stored settings not applied:</b> {view.problem.message}
          <div class="small">Reset them (or set working values) below: {view.problem.keys.join(", ")}.</div>
        </div>
      )}
      {GROUPS.map((g) => (
        <Group key={g.prefix} group={g} settings={view.settings.filter((s) => s.key.startsWith(g.prefix))} onSaved={setView} />
      ))}
      <Webhooks />
      <div class="panel">
        <h2>Fixed by the environment</h2>
        <dl class="kv">
          {Object.entries(view.read_only).map(([k, v]) => [
            <dt key={`${k}-k`}>{k}</dt>,
            <dd key={`${k}-v`} class="mono">
              {typeof v === "boolean" ? (v ? "yes" : "no") : String(v)}
            </dd>,
          ])}
        </dl>
      </div>
    </>
  );
}

function Group(props: { group: (typeof GROUPS)[number]; settings: Setting[]; onSaved: (v: SettingsView) => void }) {
  const { group, settings } = props;
  // key → new value ("" + secret = keep; null = drop the override)
  const [edits, setEdits] = useState<Record<string, string | null>>({});
  const [busy, setBusy] = useState(false);
  const [test, setTest] = useState<{ ok: boolean; detail: string; ms: number } | null>(null);
  const changes = Object.fromEntries(Object.entries(edits).filter(([k, v]) => v !== "" || !settings.find((s) => s.key === k)?.secret));

  async function save(reindex = false) {
    setBusy(true);
    try {
      const r = await put<{ settings: SettingsView; reindexed: boolean }>("/api/settings", changes, reindex ? { reindex: true } : undefined);
      props.onSaved(r.settings);
      setEdits({});
      toast(r.reindexed ? "Saved — the index is being rebuilt" : "Saved");
    } catch (e) {
      if (e instanceof ApiError && e.status === 409) {
        if (confirm(`${e.message}\n\nRebuild the index now?`)) return save(true);
      } else toast(errorText(e), "bad");
    } finally {
      setBusy(false);
    }
  }

  async function runTest() {
    setTest(null);
    setBusy(true);
    try {
      setTest(await post("/api/settings/test", { target: group.test, changes }));
    } catch (e) {
      setTest({ ok: false, detail: errorText(e), ms: 0 });
    } finally {
      setBusy(false);
    }
  }

  return (
    <div class="panel">
      <div class="spread">
        <h2>{group.title}</h2>
        <div class="row center">
          {group.test && (
            <button class="ghost small" onClick={runTest} disabled={busy}>
              Test connection
            </button>
          )}
          <button class="small" onClick={() => save()} disabled={busy || Object.keys(changes).length === 0}>
            Save
          </button>
        </div>
      </div>
      {group.note && <p class="muted small">{group.note}</p>}
      {test && (
        <p class={test.ok ? "small" : "err small"}>
          <Badge tone={test.ok ? "ok" : "bad"}>{test.ok ? "works" : "failed"}</Badge> {test.detail}
          {test.ms ? <span class="muted"> · {test.ms} ms</span> : null}
        </p>
      )}
      {settings.map((s) => (
        <SettingRow key={s.key} s={s} value={edits[s.key]} onChange={(v) => setEdits({ ...edits, [s.key]: v })} />
      ))}
    </div>
  );
}

function SettingRow(props: { s: Setting; value: string | null | undefined; onChange: (v: string | null) => void }) {
  const { s, value } = props;
  const current = s.secret ? "" : s.value === null || s.value === undefined ? "" : String(s.value);
  const shown = value === undefined ? current : value ?? "";
  return (
    <div class="setting">
      <div>
        <div class="mono">{s.key}</div>
        <div class="small muted">
          <Badge tone={s.source === "stored" ? "accent" : s.source === "env" ? "ok" : "muted"}>{s.source}</Badge>{" "}
          {s.held && (
            <>
              <Badge tone="bad" title="stored, but the server could not run with it; the value shown is the one in force">
                not applied
              </Badge>{" "}
            </>
          )}
          <span title="the environment variable">{s.env}</span>
        </div>
      </div>
      <div class="stack" style={{ gap: "4px" }}>
        <div class="row center">
          <input
            class="grow"
            type={s.secret ? "password" : "text"}
            value={shown}
            placeholder={s.secret ? (s.set ? `set${s.display ? ` — ${s.display}` : ""} (type to replace)` : "not set") : "default"}
            onInput={(e) => props.onChange(e.currentTarget.value)}
            autoComplete="off"
          />
          {s.source === "stored" && (
            <button class="ghost small" title="drop the stored value (back to the environment's)" onClick={() => props.onChange(null)}>
              {value === null ? "will reset" : "Reset"}
            </button>
          )}
        </div>
        <div class="small muted">{s.help}</div>
      </div>
    </div>
  );
}

type Hook = { id: string; url: string; events: string[]; enabled: boolean; description?: string; created_at: string };
type Delivery = { id: string; event_type: string; status: string; attempts: number; status_code?: number; error?: string; finished_at: string };

function Webhooks() {
  const [hooks, setHooks] = useState<Hook[] | null>(null);
  const [form, setForm] = useState({ url: "", events: "document.*\ncollection.sync_finished" });
  const [secret, setSecret] = useState<string | null>(null);
  const [log, setLog] = useState<{ id: string; list: Delivery[] } | null>(null);
  const load = () => get<{ webhooks: Hook[] }>("/api/webhooks").then((r) => setHooks(r.webhooks));
  useEffect(() => {
    load();
  }, []);

  async function create(e: Event) {
    e.preventDefault();
    try {
      const r = await post<Hook & { secret: string }>("/api/webhooks", { url: form.url, events: lines(form.events) });
      setSecret(r.secret);
      setForm({ ...form, url: "" });
      load();
    } catch (err) {
      toast(errorText(err), "bad");
    }
  }

  async function test(h: Hook) {
    try {
      const d = await post<Delivery>(`/api/webhooks/${h.id}/test`);
      toast(d.status === "delivered" ? `Delivered (${d.status_code})` : `Failed: ${d.error ?? d.status_code}`, d.status === "delivered" ? "ok" : "bad");
      if (log?.id === h.id) showLog(h);
    } catch (e) {
      toast(errorText(e), "bad");
    }
  }

  async function showLog(h: Hook) {
    const r = await get<{ deliveries: Delivery[] }>(`/api/webhooks/${h.id}/deliveries`);
    setLog({ id: h.id, list: r.deliveries });
  }

  return (
    <div class="panel">
      <h2>Webhooks</h2>
      <p class="muted small">
        Each matching event is POSTed as JSON, signed: <code>X-Docling-Signature: sha256=</code>HMAC-SHA256 of{" "}
        <code>{"{X-Docling-Timestamp}.{body}"}</code> under the webhook's secret.
      </p>
      {secret && (
        <p class="small">
          <Badge tone="warn">shown once</Badge> Signing secret: <code>{secret}</code>{" "}
          <button class="ghost small" onClick={() => setSecret(null)}>
            Done
          </button>
        </p>
      )}
      {!hooks ? (
        <Spinner />
      ) : hooks.length === 0 ? (
        <Empty>No webhooks.</Empty>
      ) : (
        <table>
          <tbody>
            {hooks.map((h) => (
              <tr key={h.id}>
                <td class="wrap mono">{h.url}</td>
                <td class="small">{h.events.join(", ")}</td>
                <td>
                  <Badge tone={h.enabled ? "ok" : "warn"}>{h.enabled ? "on" : "paused"}</Badge>
                </td>
                <td class="row center">
                  <button class="ghost small" onClick={() => test(h)}>
                    Test
                  </button>
                  <button class="ghost small" onClick={() => showLog(h)}>
                    Deliveries
                  </button>
                  <button class="ghost small" onClick={() => put(`/api/webhooks/${h.id}`, { enabled: !h.enabled }).then(load)}>
                    {h.enabled ? "Pause" : "Enable"}
                  </button>
                  <button class="danger small" onClick={() => confirm(`Delete the webhook to ${h.url}?`) && del(`/api/webhooks/${h.id}`).then(load)}>
                    Delete
                  </button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      {log && (
        <div style={{ marginTop: "10px" }}>
          <h3>Recent deliveries</h3>
          {log.list.length === 0 ? (
            <Empty>None yet.</Empty>
          ) : (
            <table>
              <tbody>
                {log.list.map((d) => (
                  <tr key={d.id}>
                    <td>{d.event_type}</td>
                    <td>
                      <Badge tone={stateTone(d.status)}>{d.status}</Badge>
                    </td>
                    <td class="small">{d.status_code ?? ""} {d.error ?? ""}</td>
                    <td class="small muted">
                      {d.attempts} attempt(s) · {ago(d.finished_at)}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </div>
      )}
      <form class="row" style={{ marginTop: "12px" }} onSubmit={create}>
        <label class="field grow">
          URL
          <input value={form.url} placeholder="https://example.com/hooks/docling" onInput={(e) => setForm({ ...form, url: e.currentTarget.value })} />
        </label>
        <label class="field grow">
          Events (patterns, one per line)
          <textarea rows={2} value={form.events} onInput={(e) => setForm({ ...form, events: e.currentTarget.value })} />
        </label>
        <button type="submit" disabled={!form.url.trim()}>
          Add webhook
        </button>
      </form>
    </div>
  );
}
