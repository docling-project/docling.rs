// The docling-rag web app (#1362): settings, connections, collections,
// documents, search and chat over the server's REST API and event stream.
// Hash routes (#/search, #/documents/<id>, …) keep the server's job to one
// page.

import { render } from "preact";
import { useEffect, useState } from "preact/hooks";
import { apiKey, get, onUnauthorized, prefs, setApiKey, setPref } from "./api";
import { connectEvents, onStreamState, reconnectEvents } from "./events";
import { Chat } from "./pages/Chat";
import { Collections } from "./pages/Collections";
import { Connections } from "./pages/Connections";
import { Documents } from "./pages/Documents";
import { Search } from "./pages/Search";
import { Settings } from "./pages/Settings";
import "./style.css";
import { Toasts } from "./ui";

const PAGES = [
  ["search", "Search"],
  ["chat", "Chat"],
  ["documents", "Documents"],
  ["collections", "Collections"],
  ["connections", "Connections"],
  ["settings", "Settings"],
] as const;

// The colour theme: "system" leaves the attribute off, so the stylesheet's
// media query follows the system's scheme; "light" and "dark" set it. Applied
// here, before the first render, so a stored choice never flashes the other.
const THEMES = ["system", "light", "dark"] as const;
type Theme = (typeof THEMES)[number];

function storedTheme(): Theme {
  const t = prefs<string>("theme", "system");
  return t === "light" || t === "dark" ? t : "system";
}

function applyTheme(t: Theme) {
  const root = document.documentElement;
  if (t === "system") delete root.dataset.theme;
  else root.dataset.theme = t;
  // The browser's own chrome follows: both theme-color tags say the chosen one.
  const tint = { light: "#f4efe2", dark: "#1b1814" };
  document.querySelectorAll<HTMLMetaElement>('meta[name="theme-color"]').forEach((m) => {
    m.content = t === "system" ? (m.media.includes("dark") ? tint.dark : tint.light) : tint[t];
  });
}

applyTheme(storedTheme());

function useRoute(): string[] {
  const parse = () => (location.hash.replace(/^#\/?/, "") || "search").split("/").map(decodeURIComponent);
  const [route, setRoute] = useState(parse);
  useEffect(() => {
    const f = () => setRoute(parse());
    addEventListener("hashchange", f);
    return () => removeEventListener("hashchange", f);
  }, []);
  return route;
}

function KeyPrompt(props: { onDone: () => void; onClose?: () => void; refused: boolean }) {
  const [k, setK] = useState(apiKey());
  // Closable only with a key to go back to (the first visit needs one).
  const close = props.onClose;
  useEffect(() => {
    if (!close) return;
    const f = (e: KeyboardEvent) => e.key === "Escape" && close();
    addEventListener("keydown", f);
    return () => removeEventListener("keydown", f);
  }, [close]);
  return (
    <div class="modal-bg" onClick={(e) => close && e.target === e.currentTarget && close()}>
      <form
        class="modal stack"
        onSubmit={(e) => {
          e.preventDefault();
          setApiKey(k.trim());
          reconnectEvents();
          props.onDone();
        }}
      >
        <div class="spread">
          <h2 style={{ margin: 0 }}>API key</h2>
          {close && (
            <button type="button" class="ghost small" aria-label="Close" title="Close (Esc)" onClick={close}>
              ✕
            </button>
          )}
        </div>
        <p class="muted small">
          One of the server's <code>RAG_API_KEYS</code>. It stays in this browser (localStorage) and goes with every
          request.
        </p>
        {props.refused && <p class="err">The server refused the key.</p>}
        <input type="password" value={k} onInput={(e) => setK(e.currentTarget.value)} autoFocus placeholder="key" />
        <div class="row">
          <button type="submit" disabled={!k.trim()}>
            Save
          </button>
          {close && (
            <button type="button" class="ghost" onClick={close}>
              Cancel
            </button>
          )}
        </div>
      </form>
    </div>
  );
}

function App() {
  const route = useRoute();
  const [askKey, setAskKey] = useState(!apiKey());
  const [refused, setRefused] = useState(false);
  const [health, setHealth] = useState<{ ok: boolean; llm: boolean; model?: string }>({ ok: false, llm: false });
  const [stream, setStream] = useState(false);
  const [theme, setTheme] = useState<Theme>(storedTheme);
  const chooseTheme = (t: Theme) => {
    setPref("theme", t);
    applyTheme(t);
    setTheme(t);
  };

  useEffect(
    () =>
      onUnauthorized(() => {
        setRefused(true);
        setAskKey(true);
      }),
    [],
  );
  useEffect(() => {
    const poll = () =>
      fetch("/health")
        .then((r) => r.json())
        .then((h) => setHealth({ ok: h.status === "ok", llm: !!h.llm, model: h.llm_model }))
        .catch(() => setHealth({ ok: false, llm: false }));
    poll();
    const t = setInterval(poll, 15000);
    return () => clearInterval(t);
  }, []);
  useEffect(() => {
    if (!askKey) connectEvents();
  }, [askKey]);
  useEffect(() => onStreamState(setStream), []);

  const page = route[0];
  const body = (() => {
    switch (page) {
      case "chat":
        return <Chat llm={health.llm} />;
      case "documents":
        return <Documents id={route[1]} />;
      case "collections":
        return <Collections id={route[1]} />;
      case "connections":
        return <Connections />;
      case "settings":
        return <Settings />;
      default:
        return <Search llm={health.llm} model={health.model} />;
    }
  })();

  return (
    <div class="layout">
      <nav class="side">
        <div class="brand">docling-rag</div>
        {PAGES.map(([id, label]) => (
          <a key={id} href={`#/${id}`} class={page === id || (!page && id === "search") ? "active" : ""}>
            {label}
          </a>
        ))}
        <div class="foot">
          <span title="GET /health">
            <span class={`dot ${health.ok ? "ok" : "bad"}`} />
            server {health.ok ? "up" : "unreachable"}
          </span>
          <span title="the event stream (WebSocket)">
            <span class={`dot ${stream ? "ok" : "bad"}`} />
            live updates {stream ? "on" : "off"}
          </span>
          <span title="answers and chat need an LLM (Settings → LLM)">
            <span class={`dot ${health.llm ? "ok" : ""}`} />
            {health.llm ? `LLM: ${health.model ?? "on"}` : "no LLM"}
          </span>
          <a href="#" onClick={(e) => (e.preventDefault(), setRefused(false), setAskKey(true))}>
            API key…
          </a>
          <div class="theme" role="group" aria-label="Colour theme">
            {THEMES.map((t) => (
              <button type="button" key={t} aria-pressed={theme === t} onClick={() => chooseTheme(t)}>
                {t}
              </button>
            ))}
          </div>
        </div>
      </nav>
      <main key={askKey ? "locked" : "open"}>{askKey ? null : body}</main>
      {askKey && (
        <KeyPrompt
          refused={refused}
          onClose={apiKey() && !refused ? () => setAskKey(false) : undefined}
          onDone={() => {
            setAskKey(false);
            setRefused(false);
            get("/api/stats").catch(() => undefined);
          }}
        />
      )}
      <Toasts />
    </div>
  );
}

render(<App />, document.getElementById("app")!);
