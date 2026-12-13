// The REST client: every call carries the API key the user stored in this
// browser (localStorage keeps the key and UI preferences, nothing else).

const KEY = "docling-rag.key";
const PREFS = "docling-rag.prefs";

export function apiKey(): string {
  try {
    return localStorage.getItem(KEY) ?? "";
  } catch {
    return "";
  }
}

export function setApiKey(k: string) {
  try {
    localStorage.setItem(KEY, k);
  } catch {
    /* private mode: the key lives for this page only */
  }
  memoryKey = k;
}

let memoryKey = "";
const key = () => apiKey() || memoryKey;

export function prefs<T>(name: string, fallback: T): T {
  try {
    const all = JSON.parse(localStorage.getItem(PREFS) ?? "{}");
    return name in all ? (all[name] as T) : fallback;
  } catch {
    return fallback;
  }
}

export function setPref(name: string, value: unknown) {
  try {
    const all = JSON.parse(localStorage.getItem(PREFS) ?? "{}");
    all[name] = value;
    localStorage.setItem(PREFS, JSON.stringify(all));
  } catch {
    /* ignore */
  }
}

export class ApiError extends Error {
  constructor(
    public status: number,
    message: string,
    public body: unknown,
  ) {
    super(message);
  }
}

/** Listeners told when the server refuses the key (the app asks again). */
const unauthorized = new Set<() => void>();
export function onUnauthorized(f: () => void) {
  unauthorized.add(f);
  return () => unauthorized.delete(f);
}

export async function api<T = any>(
  method: string,
  path: string,
  body?: unknown,
  query?: Record<string, string | number | boolean | undefined | null>,
): Promise<T> {
  const url = new URL(path, location.origin);
  for (const [k, v] of Object.entries(query ?? {})) {
    if (v !== undefined && v !== null && v !== "") url.searchParams.set(k, String(v));
  }
  const headers: Record<string, string> = { "X-Api-Key": key() };
  if (body !== undefined) headers["Content-Type"] = "application/json";
  const r = await fetch(url, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await r.text();
  let data: any = text;
  try {
    data = text ? JSON.parse(text) : null;
  } catch {
    /* plain text (Markdown) */
  }
  if (r.status === 401) unauthorized.forEach((f) => f());
  if (!r.ok) {
    const msg = (data && typeof data === "object" && data.error) || `${r.status} ${r.statusText}`;
    throw new ApiError(r.status, String(msg), data);
  }
  return data as T;
}

export const get = <T = any>(path: string, query?: Parameters<typeof api>[3]) =>
  api<T>("GET", path, undefined, query);
export const post = <T = any>(path: string, body?: unknown, query?: Parameters<typeof api>[3]) =>
  api<T>("POST", path, body ?? {}, query);
export const put = <T = any>(path: string, body?: unknown, query?: Parameters<typeof api>[3]) =>
  api<T>("PUT", path, body ?? {}, query);
export const del = <T = any>(path: string) => api<T>("DELETE", path);

/** A document's Markdown and whether it is partial (still converting). */
export async function markdown(id: string): Promise<{ text: string; partial: boolean } | null> {
  const r = await fetch(new URL(`/api/documents/${encodeURIComponent(id)}/markdown`, location.origin), {
    headers: { "X-Api-Key": key() },
  });
  if (r.status === 401) unauthorized.forEach((f) => f());
  if (!r.ok) return null;
  return { text: await r.text(), partial: r.headers.get("x-docling-partial") === "true" };
}

/** Upload a file through the ingest pipeline (`POST /api/documents`). */
export async function upload(file: File, flags: Record<string, boolean>): Promise<any> {
  const url = new URL("/api/documents", location.origin);
  url.searchParams.set("name", file.name);
  for (const [k, v] of Object.entries(flags)) if (v) url.searchParams.set(k, "true");
  const r = await fetch(url, { method: "POST", headers: { "X-Api-Key": key() }, body: file });
  const data = await r.json().catch(() => null);
  if (r.status === 401) unauthorized.forEach((f) => f());
  if (!r.ok) throw new ApiError(r.status, (data && data.error) || `${r.status} ${r.statusText}`, data);
  return data;
}

// ------------------------------------------------------------------ types

export interface Doc {
  id: string;
  title: string;
  source_uri: string;
  hash: string;
  created_at: string;
  collection_id?: string | null;
  metadata: Record<string, any>;
}

export interface Chunk {
  id: string;
  doc_id: string;
  ordinal: number;
  text: string;
  metadata: any;
}

export interface Hit {
  chunk: Chunk;
  score: number;
  context?: string;
  document?: {
    id: string;
    title: string;
    source_uri: string;
    collection_id?: string | null;
    path?: string | null;
    source_url?: string | null;
  } | null;
}

export interface CollectionStatus {
  state: string;
  last_sync_started?: string;
  last_sync_finished?: string;
  last_error?: string;
  files: number;
  indexed: number;
  failed: number;
}

/** Where a search's time went (ms per stage). */
export interface Timings {
  embed_ms: number;
  embed_cached: number;
  vector_ms: number;
  keyword_ms: number;
  llm_query_ms: number;
  rerank_ms: number;
  llm_answer_ms: number;
  total_ms: number;
}

export interface Progress {
  stage: "parsing" | "chunking" | "embedding" | string;
  doc_id?: string;
  pages_done?: number;
  pages_total?: number;
  chunks: number;
  chunks_total?: number;
  percent: number;
}

export interface LiveSync {
  started_at: string;
  queued: number;
  done: number;
  failed: number;
  files: Record<string, { path: string; started_at: string; progress: Progress }>;
}

export interface Conversion {
  /** "" = the server's RAG_OCR_LANG, "en", "ch" or "cyrillic" (Tesseract rus+eng). */
  ocr_lang: string;
  table_former: boolean;
  pdf_structure: boolean;
  force_ocr: boolean;
}

export const DEFAULT_CONVERSION: Conversion = { ocr_lang: "", table_former: true, pdf_structure: true, force_ocr: false };

export interface Collection {
  id: string;
  name: string;
  kind: "folder" | "gdrive";
  root: string;
  connection?: string;
  mime_types?: string[];
  include: string[];
  exclude: string[];
  poll_secs: number;
  enabled: boolean;
  /** How its PDFs and images are converted. */
  conversion?: Conversion;
  created_at: string;
  updated_at: string;
  status: CollectionStatus;
  /** The sync running now, if any. */
  live?: LiveSync;
}

export interface Connection {
  id: string;
  name: string;
  kind: string;
  auth: string;
  account?: string;
  state: string;
  last_error?: string;
  created_at: string;
}

export interface FileEntry {
  uri: string;
  rel_path: string;
  version: string;
  status: string;
  error?: string;
  doc_id?: string | null;
  collection_id?: string;
  collection?: string;
}

export interface Setting {
  key: string;
  env: string;
  secret: boolean;
  reindexes: boolean;
  source: "stored" | "env" | "default";
  help: string;
  value?: unknown;
  set?: boolean;
  display?: string;
  /** Stored, but not in force (the server could not start with it). */
  held?: boolean;
}

export interface SettingsView {
  settings: Setting[];
  problem?: { message: string; keys: string[] } | null;
  read_only: Record<string, unknown>;
}

export interface RagEvent {
  id: string;
  type: string;
  ts: string;
  collection_id?: string;
  document_id?: string;
  uri?: string;
  data: any;
}
