// One WebSocket to the server's event stream for the whole app, reopened
// when it drops; components subscribe to what they need. Browsers cannot
// set headers on a WebSocket, so the key travels as ?api_key=.

import { apiKey, type RagEvent } from "./api";

type Listener = (e: RagEvent) => void;
const listeners = new Set<Listener>();
const stateListeners = new Set<(up: boolean) => void>();
let socket: WebSocket | null = null;
let up = false;
let retry = 1000;

function setUp(v: boolean) {
  up = v;
  stateListeners.forEach((f) => f(v));
}

export function connectEvents() {
  if (socket || !apiKey()) return;
  const proto = location.protocol === "https:" ? "wss" : "ws";
  const url = `${proto}://${location.host}/api/events?api_key=${encodeURIComponent(apiKey())}`;
  const ws = new WebSocket(url);
  socket = ws;
  ws.onopen = () => {
    retry = 1000;
    setUp(true);
  };
  ws.onmessage = (m) => {
    try {
      const e = JSON.parse(m.data) as RagEvent;
      listeners.forEach((f) => f(e));
    } catch {
      /* not an event */
    }
  };
  ws.onclose = () => {
    socket = null;
    setUp(false);
    setTimeout(connectEvents, retry);
    retry = Math.min(retry * 2, 30000);
  };
}

export function reconnectEvents() {
  socket?.close();
}

export function onEvent(f: Listener) {
  listeners.add(f);
  return () => {
    listeners.delete(f);
  };
}

export function onStreamState(f: (up: boolean) => void) {
  stateListeners.add(f);
  f(up);
  return () => {
    stateListeners.delete(f);
  };
}
