// Accounts collections read through: Google Drive by the browser consent
// flow, or a service account's key. Local folders need no connection.

import { useEffect, useState } from "preact/hooks";
import { del, get, post, type Connection, type SettingsView } from "../api";
import { onEvent } from "../events";
import { ago, Badge, Empty, errorText, Spinner, stateTone, toast } from "../ui";

export function Connections() {
  const [list, setList] = useState<Connection[] | null>(null);
  const [settings, setSettings] = useState<SettingsView | null>(null);
  const [name, setName] = useState("Google Drive");
  const [waiting, setWaiting] = useState(false);
  const [sa, setSa] = useState({ open: false, name: "Service account", key: "", subject: "" });
  const [error, setError] = useState("");

  const refresh = () =>
    get<{ connections: Connection[] }>("/api/connections")
      .then((r) => setList(r.connections))
      .catch((e) => setError(errorText(e)));

  useEffect(() => {
    refresh();
    get<SettingsView>("/api/settings").then(setSettings).catch(() => undefined);
    return onEvent((e) => {
      if (e.type.startsWith("connection.")) {
        refresh();
        if (e.type === "connection.created") {
          setWaiting(false);
          toast("Google Drive connected");
        }
      }
    });
  }, []);

  const clientId = settings?.settings.find((s) => s.key === "google.client_id")?.value as string | null | undefined;
  const clientSecret = settings?.settings.find((s) => s.key === "google.client_secret")?.set;
  const redirect = settings?.read_only.oauth_redirect as string | undefined;
  const masterKey = settings?.read_only.master_key as boolean | undefined;

  async function connectGoogle() {
    try {
      const r = await get<{ auth_url: string }>("/api/oauth/google/start", { name });
      // The consent page in a new tab; its callback stores the connection
      // and the event stream tells this page.
      window.open(r.auth_url, "_blank", "noopener");
      setWaiting(true);
    } catch (e) {
      toast(errorText(e), "bad");
    }
  }

  async function addServiceAccount(e: Event) {
    e.preventDefault();
    let key: unknown;
    try {
      key = JSON.parse(sa.key);
    } catch {
      toast("The key is not JSON: paste the downloaded key file's content", "bad");
      return;
    }
    try {
      await post("/api/connections", { name: sa.name, service_account: key, subject: sa.subject || undefined });
      toast("Service account connected");
      setSa({ open: false, name: "Service account", key: "", subject: "" });
      refresh();
    } catch (err) {
      toast(errorText(err), "bad");
    }
  }

  async function remove(c: Connection) {
    if (!confirm(`Remove the connection “${c.name}”? Its stored credentials are deleted.`)) return;
    try {
      await del(`/api/connections/${c.id}`);
      toast("Connection removed");
      refresh();
    } catch (e: any) {
      const users = e?.body?.collections as string[] | undefined;
      toast(users ? `Collections still use it: ${users.length}. Delete or move them first.` : errorText(e), "bad");
    }
  }

  return (
    <>
      <h1>Connections</h1>
      {masterKey === false && (
        <div class="panel err">
          RAG_MASTER_KEY is not set: the server cannot store credentials. Set it (a random value of 16+ characters) and restart.
        </div>
      )}
      <div class="panel stack">
        <h2>Google Drive — your account</h2>
        {clientId && clientSecret ? (
          <>
            <p class="muted small">
              Opens Google's consent page in a new tab (read-only access to Drive). When you allow it, the connection appears below.
            </p>
            <div class="row">
              <label class="field grow">
                Name
                <input value={name} onInput={(e) => setName(e.currentTarget.value)} />
              </label>
              <button onClick={connectGoogle} disabled={!masterKey}>
                {waiting ? <><Spinner /> waiting for Google…</> : "Connect Google Drive"}
              </button>
            </div>
          </>
        ) : (
          <p class="muted small">
            Needs a Google OAuth client: create one (type “Web application”) in the Google Cloud console, enable the Drive
            API, register the redirect URI <code>{redirect ?? "…/oauth/callback"}</code>, then enter its id and secret
            under <a href="#/settings">Settings → Google Drive</a>.
          </p>
        )}
      </div>
      <div class="panel stack">
        <div class="spread">
          <h2>Google Drive — service account</h2>
          <button class="ghost small" onClick={() => setSa({ ...sa, open: !sa.open })}>
            {sa.open ? "Cancel" : "Add"}
          </button>
        </div>
        <p class="muted small">
          For shared drives and servers: share the folder (or shared drive) with the service account's e-mail and paste
          its JSON key. The key is checked, then stored sealed; it is never shown again.
        </p>
        {sa.open && (
          <form class="stack" onSubmit={addServiceAccount}>
            <div class="row">
              <label class="field grow">
                Name
                <input value={sa.name} onInput={(e) => setSa({ ...sa, name: e.currentTarget.value })} />
              </label>
              <label class="field grow">
                Act as (domain-wide delegation, optional)
                <input value={sa.subject} placeholder="user@example.com" onInput={(e) => setSa({ ...sa, subject: e.currentTarget.value })} />
              </label>
            </div>
            <label class="field">
              JSON key
              <textarea rows={6} value={sa.key} placeholder='{"type": "service_account", …}' onInput={(e) => setSa({ ...sa, key: e.currentTarget.value })} />
            </label>
            <div class="row">
              <button type="submit" disabled={!sa.key.trim() || !masterKey}>
                Connect
              </button>
            </div>
          </form>
        )}
      </div>
      <div class="panel">
        <h2>Connected accounts</h2>
        {error && <div class="err">{error}</div>}
        {!list ? (
          <Spinner />
        ) : list.length === 0 ? (
          <Empty>No connections. Local folders need none — add them under Collections.</Empty>
        ) : (
          <table>
            <thead>
              <tr>
                <th>Name</th>
                <th>Account</th>
                <th>Kind</th>
                <th>State</th>
                <th>Since</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {list.map((c) => (
                <tr key={c.id}>
                  <td>{c.name}</td>
                  <td>{c.account ?? <span class="muted">—</span>}</td>
                  <td>{c.auth === "oauth" ? "Google (OAuth)" : "service account"}</td>
                  <td>
                    <Badge tone={stateTone(c.state)} title={c.last_error}>
                      {c.state}
                    </Badge>
                    {c.last_error && <div class="err small">{c.last_error}</div>}
                  </td>
                  <td class="muted">{ago(c.created_at)}</td>
                  <td>
                    <button class="danger small" onClick={() => remove(c)}>
                      Remove
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>
    </>
  );
}
