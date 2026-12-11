// @vitest-environment jsdom
//
// C8 (useAgent half) — the `loadError` BOOLEAN (locked design):
//   true ONLY for an error frame, or an unintentional socket close, while
//   the bound convo has NO live content yet; cleared on the first valid
//   live frame for the current binding or on a rebind. A fresh null-convo
//   error, a cache miss, a slow cache and a compaction never set it.
//   (Existing raw `error` AFTER live content is out of scope: it must not
//   raise the boolean either.)
//
// Runtime-RED: `AgentConnection` has no `loadError` field yet.

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { indexedDB as fakeIndexedDB } from "fake-indexeddb";
import { useAgent } from "./useAgent";
import { createConversationCache, type ConversationCache } from "./conversationCache";

class FakeWebSocket {
  static instances: FakeWebSocket[] = [];
  url: string;
  readyState = 1;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  sent: string[] = [];

  constructor(url: string) {
    this.url = url;
    FakeWebSocket.instances.push(this);
    queueMicrotask(() => this.onopen?.());
  }

  send(data: string): void {
    this.sent.push(data);
  }

  close(): void {
    this.readyState = 3;
    queueMicrotask(() => this.onclose?.());
  }
}

let cache: ConversationCache | null = null;

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(async () => {
  Object.defineProperty(globalThis, "indexedDB", {
    value: fakeIndexedDB,
    writable: true,
    configurable: true,
  });
  localStorage.clear();
  window.history.replaceState(null, "", "/");
  FakeWebSocket.instances = [];
  if (!cache) cache = await createConversationCache();
  else await cache.purgeOrigin("http://remote.example.com");
});

afterEach(() => {
  FakeWebSocket.instances = [];
});

function stateFrame(convoId: string, content = "hello") {
  return {
    chat: {
      messages: [{ role: "user", content, timestamp: "t1" }],
      auto_scroll: false,
      scroll_offset: 0,
    },
    todo: { visible: false, items: [] },
    stats: {
      total_input_tokens: 0,
      total_output_tokens: 0,
      total_api_calls: 0,
      total_cost: 0,
      model: "m",
      provider_name: "p",
      model_alias: "a",
    },
    context: {
      current_usage: 0,
      window_size: 1000,
      compaction_enabled: true,
      compaction_threshold: 0.8,
    },
    conversation: { id: convoId, name: "test" },
    history_epoch: 1,
    is_running: false,
    is_command: false,
    command_running: false,
    stop_requested: false,
    stop_pending: false,
    pending: false,
    status: null,
    status_message: null,
    exit_requested: false,
    bg: { running_count: 0, recent_summaries: [] },
    bash_panel: { kind: "idle" },
    is_loading: false,
    catalog: [],
    selection: { profile: "remote", agent: "agent" },
    profile_pinned: false,
    settings_available: true,
  };
}

let root: Root | null = null;
let container: HTMLDivElement | null = null;
let conn: { loadError: boolean; state: { chat: { messages: unknown[] } } | null } | null = null;

function Harness() {
  conn = useAgent() as unknown as typeof conn;
  return null;
}

async function mountAgent(): Promise<void> {
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
  await act(async () => {
    root!.render(<Harness />);
  });
  await act(async () => {
    await Promise.resolve();
  });
}

async function flush(ms = 30): Promise<void> {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
}

async function feed(frame: object): Promise<void> {
  const ws = FakeWebSocket.instances.at(-1)!;
  await act(async () => {
    ws.onmessage?.({ data: JSON.stringify(frame) });
  });
}

async function resetAgent(): Promise<void> {
  const current = root;
  if (current) await act(async () => current.unmount());
  root = null;
  if (container) {
    container.remove();
    container = null;
  }
  FakeWebSocket.instances = [];
  conn = null;
}

const stubIo = () => {
  vi.stubGlobal("WebSocket", FakeWebSocket);
  vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));
};

describe("loadError boolean", () => {
  it("is true for an error frame before any live content on a bound convo", async () => {
    window.history.replaceState(null, "", "/?convo=err1&profile=remote");
    stubIo();
    await mountAgent();
    await feed({ type: "attached", convo: "err1" });
    await feed({ type: "error", message: "remote exploded" });
    await flush(20);
    expect(conn!.loadError).toBe(true);
    await resetAgent();
    vi.unstubAllGlobals();
  });

  it("clears on the first valid live frame for the current binding", async () => {
    window.history.replaceState(null, "", "/?convo=err2&profile=remote");
    stubIo();
    await mountAgent();
    await feed({ type: "attached", convo: "err2" });
    await feed({ type: "error", message: "boom" });
    await flush(20);
    expect(conn!.loadError).toBe(true);
    await feed({ type: "state", state: stateFrame("err2") });
    await flush(20);
    expect(conn!.loadError).toBe(false);
    await resetAgent();
    vi.unstubAllGlobals();
  });

  it("clears on a rebind", async () => {
    window.history.replaceState(null, "", "/?convo=err3&profile=remote");
    stubIo();
    await mountAgent();
    await feed({ type: "attached", convo: "err3" });
    await feed({ type: "error", message: "boom" });
    await flush(20);
    expect(conn!.loadError).toBe(true);
    // The server mints a different conversation: a rebind clears the error.
    await feed({ type: "attached", convo: "err3-fresh" });
    await flush(20);
    expect(conn!.loadError).toBe(false);
    await resetAgent();
    vi.unstubAllGlobals();
  });

  it("stays false for a raw error AFTER live content (out of scope)", async () => {
    window.history.replaceState(null, "", "/?convo=err4&profile=remote");
    stubIo();
    await mountAgent();
    await feed({ type: "attached", convo: "err4" });
    await feed({ type: "state", state: stateFrame("err4") });
    await flush(20);
    await feed({ type: "error", message: "late failure" });
    await flush(20);
    expect(conn!.loadError).toBe(false);
    await resetAgent();
    vi.unstubAllGlobals();
  });

  it("is false for an error on a FRESH null-convo chat", async () => {
    window.history.replaceState(null, "", "/"); // no ?convo= — nothing bound
    stubIo();
    await mountAgent();
    await feed({ type: "error", message: "boom" });
    await flush(20);
    expect(conn!.loadError).toBe(false);
    await resetAgent();
    vi.unstubAllGlobals();
  });

  it("is true for an unintentional socket close before content, cleared by live recovery", async () => {
    window.history.replaceState(null, "", "/?convo=err5&profile=remote");
    stubIo();
    await mountAgent();
    await feed({ type: "attached", convo: "err5" });
    await flush(20);

    // Unasked close (FakeWebSocket.close fires onclose like a dead pipe).
    act(() => FakeWebSocket.instances.at(-1)!.close());
    await flush(20);
    expect(conn!.loadError).toBe(true);

    // The reconnect's live frame clears it.
    await flush(700); // capped backoff reconnect
    const fresh = FakeWebSocket.instances.at(-1)!;
    await act(async () => {
      fresh.onmessage?.({ data: JSON.stringify({ type: "state", state: stateFrame("err5") }) });
    });
    await flush(20);
    expect(conn!.loadError).toBe(false);
    await resetAgent();
    vi.unstubAllGlobals();
  });

  it("is false for a cache miss and for a compacted (epoch-bumped) frame", async () => {
    // Cache miss: nothing stored, no error frames — no generic error.
    window.history.replaceState(null, "", "/?convo=miss&profile=remote");
    stubIo();
    await mountAgent();
    await feed({ type: "attached", convo: "miss" });
    await flush(30);
    expect(await cache!.getOpenedContent("remote", "miss")).toBeNull();
    expect(conn!.loadError).toBe(false);

    // Compaction: an epoch-bumped full frame is live content, not an error.
    const compacted = stateFrame("miss", "after-compaction");
    (compacted as { history_epoch: number }).history_epoch = 2;
    await feed({ type: "state", state: compacted });
    await flush(20);
    expect(conn!.loadError).toBe(false);
    await resetAgent();
    vi.unstubAllGlobals();
  });
});