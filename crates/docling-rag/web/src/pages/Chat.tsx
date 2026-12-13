// A conversation over the indexed documents. The history lives in this
// page (the server keeps none; a reload starts a new chat); each answer
// cites passages as [n], and a citation opens the passage, its document
// and its source.

import { useRef, useState } from "preact/hooks";
import { post, prefs, setPref, type Hit, type Timings } from "../api";
import { renderAnswer } from "../md";
import { errorText, Spinner } from "../ui";
import { CollectionSelect, HitView, LLM_MODES, MODES, TimingsView } from "./common";

type Turn = { role: "user" | "assistant"; content: string; citations?: Hit[]; query?: string; error?: boolean; timings?: Timings };

export function Chat(props: { llm: boolean }) {
  const [turns, setTurns] = useState<Turn[]>([]);
  const [input, setInput] = useState("");
  const [busy, setBusy] = useState(false);
  const [answer, setAnswer] = useState<boolean>(prefs("chat.answer", true));
  const [mode, setMode] = useState<string>(prefs("chat.mode", "hybrid"));
  const [k, setK] = useState<number>(prefs("chat.k", 6));
  const [rerank, setRerank] = useState<boolean>(prefs("chat.rerank", false));
  const [collection, setCollection] = useState("");
  const [focus, setFocus] = useState<{ turn: number; n: number } | null>(null);
  const end = useRef<HTMLDivElement>(null);

  const answering = answer && props.llm;

  async function send(e?: Event) {
    e?.preventDefault();
    const text = input.trim();
    if (!text || busy) return;
    const history: Turn[] = [...turns, { role: "user", content: text }];
    setTurns(history);
    setInput("");
    setBusy(true);
    setTimeout(() => end.current?.scrollIntoView({ behavior: "smooth" }), 0);
    try {
      const r = await post<{ answer: string | null; citations: Hit[]; query: string; timings?: Timings }>("/api/chat", {
        // Failed turns are not sent back: the model should not see them.
        messages: history.filter((t) => !t.error).map(({ role, content }) => ({ role, content })),
        mode,
        top_k: k,
        collection: collection || undefined,
        answer: answering,
        rerank: rerank && props.llm,
        extend: true,
      });
      const content = r.answer ?? `${r.citations.length} passages for “${r.query}”.`;
      setTurns([...history, { role: "assistant", content, citations: r.citations, query: r.query, timings: r.timings }]);
    } catch (err) {
      setTurns([...history, { role: "assistant", content: errorText(err), error: true }]);
    } finally {
      setBusy(false);
      setTimeout(() => end.current?.scrollIntoView({ behavior: "smooth" }), 0);
    }
  }

  return (
    <>
      <div class="spread">
        <h1>Chat</h1>
        <button class="ghost" disabled={!turns.length || busy} onClick={() => (setTurns([]), setFocus(null))}>
          New chat
        </button>
      </div>
      <div class="panel row">
        <label class="field">
          Mode
          <select value={answering ? "answer" : "search"} disabled={!props.llm}
            onChange={(e) => { const v = e.currentTarget.value === "answer"; setAnswer(v); setPref("chat.answer", v); }}>
            <option value="answer">Answer with citations</option>
            <option value="search">Search only</option>
          </select>
        </label>
        <label class="field">
          Retrieval
          <select value={mode} onChange={(e) => (setMode(e.currentTarget.value), setPref("chat.mode", e.currentTarget.value))}>
            {MODES.filter(([id]) => props.llm || !LLM_MODES.has(id)).map(([id, label]) => (
              <option key={id} value={id}>
                {label}
              </option>
            ))}
          </select>
        </label>
        <label class="field">
          Passages
          <input type="number" min={1} max={50} value={k} style={{ width: "70px" }}
            onInput={(e) => { const v = Number(e.currentTarget.value) || 6; setK(v); setPref("chat.k", v); }} />
        </label>
        <CollectionSelect value={collection} onChange={setCollection} label="Over" />
        <label class="check">
          <input type="checkbox" checked={rerank} disabled={!props.llm}
            onChange={(e) => (setRerank(e.currentTarget.checked), setPref("chat.rerank", e.currentTarget.checked))} />
          Rerank
        </label>
        {!props.llm && <span class="muted small">No LLM configured: search only (Settings → LLM).</span>}
      </div>
      <div class="chat">
        {turns.length === 0 && (
          <div class="empty">Ask about your documents. Follow-up questions keep the conversation's context.</div>
        )}
        {turns.map((t, i) =>
          t.role === "user" ? (
            <div key={i} class="msg user">
              {t.content}
            </div>
          ) : (
            <div key={i} class="msg assistant">
              {t.error ? (
                <div class="err">{t.content}</div>
              ) : (
                <div
                  class="md"
                  onClick={(e) => {
                    const n = (e.target as HTMLElement).dataset?.cite;
                    if (n) {
                      setFocus({ turn: i, n: Number(n) });
                      setTimeout(() => document.getElementById(`c-${i}-${n}`)?.scrollIntoView({ behavior: "smooth", block: "center" }), 0);
                    }
                  }}
                  dangerouslySetInnerHTML={{ __html: renderAnswer(t.content) }}
                />
              )}
              {t.query && t.query !== turns[i - 1]?.content && <div class="muted small">searched: “{t.query}”</div>}
              <TimingsView t={t.timings} />
              {t.citations && t.citations.length > 0 && (
                <details open={!answering || focus?.turn === i}>
                  <summary class="muted small">{t.citations.length} sources</summary>
                  <div class="citations">
                    {t.citations.map((h, j) => (
                      <div key={h.chunk.id} id={`c-${i}-${j + 1}`}>
                        <HitView hit={h} n={j + 1} focus={focus?.turn === i && focus.n === j + 1} showContext />
                      </div>
                    ))}
                  </div>
                </details>
              )}
            </div>
          ),
        )}
        {busy && (
          <div class="msg assistant">
            <Spinner /> <span class="muted">{answering ? "reading and answering…" : "searching…"}</span>
          </div>
        )}
        <div ref={end} />
      </div>
      <form class="panel row" style={{ marginTop: "14px", position: "sticky", bottom: "8px" }} onSubmit={send}>
        <label class="field grow">
          <textarea rows={2} value={input} placeholder="Ask a question (Enter to send, Shift+Enter for a new line)"
            onInput={(e) => setInput(e.currentTarget.value)}
            onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); send(); } }} />
        </label>
        <button type="submit" disabled={busy || !input.trim()}>
          Send
        </button>
      </form>
    </>
  );
}
