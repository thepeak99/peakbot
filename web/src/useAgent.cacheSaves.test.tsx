// @vitest-environment jsdom
//
// C6 — when a remote conversation state is written to the shared cache
// (locked design):
//   • opening a REMOTE conversation saves settled states;
//   • mid-turn, every >= 10 newly observed rows saves (quiesced);
//   • `visibilitychange -> hidden` saves immediately (quiesced);
//   • every cached state is quiesced (no running/status liveness);
//   • a NULL/local route stays uncached.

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
  Reflect.deleteProperty(document, "visibilityState");
});

/** A wire state frame: `count` user rows, `running` marks a live turn. */
function stateFrame(convoId: string, count: number, running: boolean) {
  return {
    chat: {
      messages: Array.from({ length: count }, (_, i) => ({
        role: "user",
        content: `m${i + 1}`,
        timestamp: `t${i + 1}`,
      })),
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
    is_running: running,
    is_command: false,
    command_running: false,
    stop_requested: false,
    stop_pending: false,
    pending: false,
    status: running ? "thinking" : null,
    status_message: running ? "working" : null,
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

function Harness() {
  useAgent();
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
}

describe("settled saves (unchanged)", () => {
  it("saves a settled remote state, quiesced", async () => {
    window.history.replaceState(null, "", "/?convo=settled&profile=remote");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "settled" });
    await feed({ type: "state", state: stateFrame("settled", 3, false) });
    await flush(50);

    const hit = await cache!.getOpenedContent("remote", "settled");
    expect(hit).not.toBeNull();
    const saved = hit!.state as Record<string, unknown>;
    expect((saved.chat as { messages: unknown[] }).messages).toHaveLength(3);
    // Quiesced: no liveness fields ride into the cache.
    expect(saved.is_running).toBe(false);
    expect(saved.status).toBeNull();
    expect(saved.status_message).toBeNull();

    await resetAgent();
    vi.unstubAllGlobals();
  });

  it("a null/local route is never cached", async () => {
    window.history.replaceState(null, "", "/?convo=local-only"); // no profile
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "local-only" });
    await feed({ type: "state", state: stateFrame("local-only", 3, false) });
    await flush(50);

    expect(await cache!.getOpenedContent(null, "local-only")).toBeNull();
    expect(await cache!.getOpenedContent("remote", "local-only")).toBeNull();

    await resetAgent();
    vi.unstubAllGlobals();
  });
});

describe("mid-turn cadence", () => {
  it("saves nothing at 9 newly observed rows and saves quiesced at 10", async () => {
    window.history.replaceState(null, "", "/?convo=midturn&profile=remote");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "midturn" });

    for (let count = 1; count <= 9; count++) {
      await feed({ type: "state", state: stateFrame("midturn", count, true) });
      await flush(5);
    }
    expect(await cache!.getOpenedContent("remote", "midturn")).toBeNull();

    await feed({ type: "state", state: stateFrame("midturn", 10, true) });
    await flush(50);
    const hit = await cache!.getOpenedContent("remote", "midturn");
    expect(hit).not.toBeNull();
    const saved = hit!.state as Record<string, unknown>;
    expect((saved.chat as { messages: unknown[] }).messages).toHaveLength(10);
    // The mid-turn save is QUIESCED — liveness never enters the cache.
    expect(saved.is_running).toBe(false);
    expect(saved.status).toBeNull();

    await resetAgent();
    vi.unstubAllGlobals();
  });
});

describe("visibilitychange hidden", () => {
  it("saves immediately, quiesced, whatever the cadence", async () => {
    window.history.replaceState(null, "", "/?convo=hidden&profile=remote");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "hidden" });
    await feed({ type: "state", state: stateFrame("hidden", 3, true) });
    await flush(10);
    // Below cadence: nothing cached yet.
    expect(await cache!.getOpenedContent("remote", "hidden")).toBeNull();

    Object.defineProperty(document, "visibilityState", {
      value: "hidden",
      configurable: true,
    });
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await flush(50);

    const hit = await cache!.getOpenedContent("remote", "hidden");
    expect(hit).not.toBeNull();
    const saved = hit!.state as Record<string, unknown>;
    expect((saved.chat as { messages: unknown[] }).messages).toHaveLength(3);
    expect(saved.is_running).toBe(false);

    await resetAgent();
    vi.unstubAllGlobals();
  });
});