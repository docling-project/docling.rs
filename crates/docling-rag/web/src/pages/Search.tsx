import { useState } from "preact/hooks";
import { post, prefs, setPref, type Hit, type Timings } from "../api";
import { renderAnswer } from "../md";
import { Empty, errorText, Spinner } from "../ui";
import { CollectionSelect, HitView, LLM_MODES, MODES, TimingsView } from "./common";

export function Search(props: { llm: boolean; model?: string }) {
  const [query, setQuery] = useState("");
  const [mode, setMode] = useState<string>(prefs("search.mode", "hybrid"));
  const [k, setK] = useState<number>(prefs("search.k", 8));
  const [collection, setCollection] = useState("");
  const [answer, setAnswer] = useState<boolean>(prefs("search.answer", false));
  const [rerank, setRerank] = useState<boolean>(prefs("search.rerank", false));
  const [extend, setExtend] = useState<boolean>(prefs("search.extend", true));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [result, setResult] = useState<{ answer?: string; results: Hit[]; ms: number; mode: string; timings?: Timings } | null>(null);
  const [focus, setFocus] = useState<number | null>(null);

  async function run(e?: Event) {
    e?.preventDefault();
    if (!query.trim()) return;
    setBusy(true);
    setError("");
    setFocus(null);
    const t = performance.now();
    try {
      const r = await post<{ answer?: string; results: Hit[]; timings?: Timings }>("/api/search", {
        query,
        mode,
        top_k: k,
        collection: collection || undefined,
        answer: answer && props.llm,
        rerank: rerank && props.llm,
        extend,
      });
      setResult({ ...r, ms: Math.round(performance.now() - t), mode });
    } catch (err) {
      setError(errorText(err));
      setResult(null);
    } finally {
      setBusy(false);
    }
  }

  const needsLlm = LLM_MODES.has(mode) && !props.llm;
  return (
    <>
      <h1>Search</h1>
      <form class="panel stack" onSubmit={run}>
        <div class="row">
          <label class="field grow">
            Query
            <input value={query} onInput={(e) => setQuery(e.currentTarget.value)} placeholder="What do you want to find?" autoFocus />
          </label>
          <button type="submit" disabled={busy || !query.trim() || needsLlm}>
            {busy ? <Spinner /> : "Search"}
          </button>
        </div>
        <div class="row">
          <label class="field">
            Mode
            <select value={mode} onChange={(e) => (setMode(e.currentTarget.value), setPref("search.mode", e.currentTarget.value))}>
              {MODES.map(([id, label]) => (
                <option key={id} value={id}>
                  {label}
                </option>
              ))}
            </select>
          </label>
          <label class="field">
            Top k
            <input type="number" min={1} max={100} value={k} style={{ width: "80px" }}
              onInput={(e) => { const v = Number(e.currentTarget.value) || 8; setK(v); setPref("search.k", v); }} />
          </label>
          <CollectionSelect value={collection} onChange={setCollection} />
          <label class="check" title={props.llm ? "" : "needs an LLM (Settings → LLM)"}>
            <input type="checkbox" checked={answer} disabled={!props.llm}
              onChange={(e) => (setAnswer(e.currentTarget.checked), setPref("search.answer", e.currentTarget.checked))} />
            LLM answer
          </label>
          <label class="check" title={props.llm ? "the LLM reorders 3×k candidates" : "needs an LLM"}>
            <input type="checkbox" checked={rerank} disabled={!props.llm}
              onChange={(e) => (setRerank(e.currentTarget.checked), setPref("search.rerank", e.currentTarget.checked))} />
            Rerank
          </label>
          <label class="check" title="show each passage with its neighbours">
            <input type="checkbox" checked={extend}
              onChange={(e) => (setExtend(e.currentTarget.checked), setPref("search.extend", e.currentTarget.checked))} />
            Context
          </label>
        </div>
        {needsLlm && <div class="muted small">This mode rewrites the query with an LLM; configure one under Settings.</div>}
      </form>
      {error && <div class="panel err">{error}</div>}
      {result?.answer && (
        <div class="panel answer">
          <div class="spread">
            <h2 style={{ margin: 0 }}>LLM answer</h2>
            <span class="muted small">
              {props.model ? `${props.model} · ` : ""}numbers cite the passages below
            </span>
          </div>
          <TimingsView t={result.timings} />
          <div
            class="md"
            onClick={(e) => {
              const n = (e.target as HTMLElement).dataset?.cite;
              if (n) {
                setFocus(Number(n));
                document.getElementById(`hit-${n}`)?.scrollIntoView({ behavior: "smooth", block: "center" });
              }
            }}
            dangerouslySetInnerHTML={{ __html: renderAnswer(result.answer) }}
          />
        </div>
      )}
      {result && (
        <div class="panel">
          <div class="spread small muted">
            <span>
              {result.results.length} passages · {result.mode}
            </span>
          </div>
          {!result.answer && <TimingsView t={result.timings} />}
          {result.results.length === 0 ? (
            <Empty>Nothing found.</Empty>
          ) : (
            result.results.map((h, i) => <HitView key={h.chunk.id} hit={h} n={i + 1} focus={focus === i + 1} showContext />)
          )}
        </div>
      )}
    </>
  );
}
