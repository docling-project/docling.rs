// Small shared pieces: badges, a pager, toasts, a confirm dialog, the
// relative-time label, the Markdown view.

import type { ComponentChildren } from "preact";
import { useEffect, useState } from "preact/hooks";
import { renderMarkdown } from "./md";

export function Badge(props: { tone?: "ok" | "bad" | "warn" | "muted" | "accent"; children: ComponentChildren; title?: string }) {
  return (
    <span class={`badge ${props.tone ?? "muted"}`} title={props.title}>
      {props.children}
    </span>
  );
}

export function stateTone(state: string): "ok" | "bad" | "warn" | "muted" | "accent" {
  switch (state) {
    case "ok":
    case "idle":
    case "indexed":
    case "delivered":
      return "ok";
    case "error":
    case "failed":
      return "bad";
    case "syncing":
      return "accent";
    case "paused":
      return "warn";
    default:
      return "muted";
  }
}

export function Pager(props: { offset: number; limit: number; total: number; onPage: (offset: number) => void }) {
  const { offset, limit, total } = props;
  const from = total === 0 ? 0 : offset + 1;
  const to = Math.min(offset + limit, total);
  return (
    <div class="pager">
      <button class="ghost" disabled={offset === 0} onClick={() => props.onPage(0)} title="First page">
        «
      </button>
      <button class="ghost" disabled={offset === 0} onClick={() => props.onPage(Math.max(0, offset - limit))}>
        ‹ Prev
      </button>
      <span class="muted">
        {from.toLocaleString()}–{to.toLocaleString()} of {total.toLocaleString()}
      </span>
      <button class="ghost" disabled={to >= total} onClick={() => props.onPage(offset + limit)}>
        Next ›
      </button>
      <button
        class="ghost"
        disabled={to >= total}
        onClick={() => props.onPage(Math.max(0, Math.floor((total - 1) / limit) * limit))}
        title="Last page"
      >
        »
      </button>
    </div>
  );
}

// ----------------------------------------------------------------- toasts

type Toast = { id: number; text: string; tone: "ok" | "bad" };
let toastId = 0;
const toastListeners = new Set<(t: Toast[]) => void>();
let toasts: Toast[] = [];

export function toast(text: string, tone: "ok" | "bad" = "ok") {
  const t = { id: ++toastId, text, tone };
  toasts = [...toasts, t];
  toastListeners.forEach((f) => f(toasts));
  setTimeout(() => {
    toasts = toasts.filter((x) => x.id !== t.id);
    toastListeners.forEach((f) => f(toasts));
  }, tone === "bad" ? 8000 : 3500);
}

export function errorText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export function Toasts() {
  const [list, setList] = useState<Toast[]>(toasts);
  useEffect(() => {
    toastListeners.add(setList);
    return () => {
      toastListeners.delete(setList);
    };
  }, []);
  return (
    <div class="toasts" role="status">
      {list.map((t) => (
        <div key={t.id} class={`toast ${t.tone}`}>
          {t.text}
        </div>
      ))}
    </div>
  );
}

export function ago(ts?: string | null): string {
  if (!ts) return "—";
  const d = new Date(ts).getTime();
  if (Number.isNaN(d)) return ts;
  const s = Math.round((Date.now() - d) / 1000);
  if (s < 60) return `${Math.max(s, 0)}s ago`;
  if (s < 3600) return `${Math.round(s / 60)} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  return new Date(ts).toLocaleDateString();
}

export function Markdown(props: { text: string; class?: string }) {
  return <div class={`md ${props.class ?? ""}`} dangerouslySetInnerHTML={{ __html: renderMarkdown(props.text) }} />;
}

export function Spinner() {
  return <span class="spinner" aria-label="loading" />;
}

export function Empty(props: { children: ComponentChildren }) {
  return <div class="empty">{props.children}</div>;
}

/** Lines of a textarea as a list (blank lines dropped). */
export function lines(s: string): string[] {
  return s
    .split(/[\n,]/)
    .map((x) => x.trim())
    .filter(Boolean);
}

export function useDebounced<T>(value: T, ms = 300): T {
  const [v, setV] = useState(value);
  useEffect(() => {
    const t = setTimeout(() => setV(value), ms);
    return () => clearTimeout(t);
  }, [value, ms]);
  return v;
}
