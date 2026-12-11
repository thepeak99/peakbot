// @vitest-environment jsdom
//
// C2 — delta recovery in useAgent (locked design):
//   • A FULL frame carrying `history_epoch` is applied and then announced
//     with `sync_anchor {n, timestamp raw, epoch}` — on the SAME socket,
//     no reconnect. An old server whose frame has no epoch gets no anchor.
//   • A new-epoch full frame re-anchors; a duplicate full frame with an
//     unchanged base does NOT reannounce.
//   • The 10-row suffix cadence is unchanged (pinned by the existing
//     useAgent.delta.test.tsx "moving anchor" suite — consolidated here).
//   • An unmergeable suffix still force-full re-attaches WITHOUT `since`.

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { indexedDB as fakeIndexedDB } from "fake-indexeddb";
import { useAgent, type AgentConnection } from "./useAgent";
import { createConversationCache, type ConversationCache } from "./conversationCache";
import type { WireChatMessage } from "./state";

// ─── fake WebSocket (useAgent.delta.test.tsx conventions) ───────────────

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

// ─── IndexedDB setup ─────────────────────────────────────────────────────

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

// ─── fixtures + mount plumbing ───────────────────────────────────────────

const RAW_TS = "2026-11-25T19:00:00.123456789+01:00";

function wireState(
  convoId: string,
  opts: {
    messages?: { content: string; timestamp: string }[];
    epoch?: number; // absent = old server: the wire field is omitted
    isRunning?: boolean;
  },
) {
  const base: Record<string, unknown> = {
    chat: {
      messages: (opts.messages ?? []).map((m) => ({
        role: "user",
        content: m.content,
        timestamp: m.timestamp,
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
    is_running: opts.isRunning ?? false,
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
  if (opts.epoch !== undefined) base.history_epoch = opts.epoch;
  return base;
}

function sentFrames(ws: FakeWebSocket): Record<string, unknown>[] {
  return ws.sent.map((s) => JSON.parse(s) as Record<string, unknown>);
}

let root: Root | null = null;
let container: HTMLDivElement | null = null;
let conn: AgentConnection | null = null;

function Harness() {
  conn = useAgent();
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

// ─── full-frame announcement ─────────────────────────────────────────────

describe("full-frame anchor announcement", () => {
  it("announces exactly one sync_anchor {n, raw timestamp, epoch} for a full frame, on one socket", async () => {
    window.history.replaceState(null, "", "/?convo=full-epoch&profile=remote");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "full-epoch" });

    await feed({
      type: "state",
      state: wireState("full-epoch", {
        messages: [
          { content: "a", timestamp: "t1" },
          { content: "b", timestamp: RAW_TS },
        ],
        epoch: 9,
      }),
    });
    await flush(20);

    const ws = FakeWebSocket.instances.at(-1)!;
    const anchors = sentFrames(ws).filter((f) => f.type === "sync_anchor");
    expect(anchors).toHaveLength(1);
    // Exact wire shape: the raw (byte-exact, never parsed) timestamp.
    expect(anchors[0]!.since).toEqual({ n: 2, timestamp: RAW_TS, epoch: 9 });
    // Announcing is an additive frame — the socket is NOT replaced.
    expect(FakeWebSocket.instances).toHaveLength(1);

    await resetAgent();
    vi.unstubAllGlobals();
  });

  it("gives an old server (full frame without epoch) no sync_anchor", async () => {
    window.history.replaceState(null, "", "/?convo=old-server&profile=remote");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "old-server" });
    await feed({
      type: "state",
      state: wireState("old-server", {
        messages: [{ content: "a", timestamp: "t1" }],
        // no history_epoch: the old server never minted one
      }),
    });
    await flush(20);

    const ws = FakeWebSocket.instances.at(-1)!;
    const anchors = sentFrames(ws).filter((f) => f.type === "sync_anchor");
    expect(anchors).toHaveLength(0);
    // The frame is still applied and rendered.
    expect(conn!.state).not.toBeNull();
    expect(conn!.state!.chat.messages).toHaveLength(1);

    await resetAgent();
    vi.unstubAllGlobals();
  });

  it("re-anchors on a new-epoch full frame", async () => {
    window.history.replaceState(null, "", "/?convo=reanchor&profile=remote");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "reanchor" });

    await feed({
      type: "state",
      state: wireState("reanchor", {
        messages: [{ content: "a", timestamp: "t1" }],
        epoch: 9,
      }),
    });
    await flush(20);
    // Then the server compacts/replaces history: epoch bumps, new base.
    await feed({
      type: "state",
      state: wireState("reanchor", {
        messages: [
          { content: "a2", timestamp: "t1" },
          { content: "b2", timestamp: "t2" },
          { content: "c2", timestamp: RAW_TS },
        ],
        epoch: 10,
      }),
    });
    await flush(20);

    const ws = FakeWebSocket.instances.at(-1)!;
    const anchors = sentFrames(ws).filter((f) => f.type === "sync_anchor");
    expect(anchors).toHaveLength(2);
    expect(anchors[0]!.since).toEqual({ n: 1, timestamp: "t1", epoch: 9 });
    expect(anchors[1]!.since).toEqual({ n: 3, timestamp: RAW_TS, epoch: 10 });
    expect(FakeWebSocket.instances).toHaveLength(1);

    await resetAgent();
    vi.unstubAllGlobals();
  });

  it("does not reannounce an unchanged base on a duplicate full frame", async () => {
    window.history.replaceState(null, "", "/?convo=dupe&profile=remote");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "dupe" });

    const frame = {
      type: "state",
      state: wireState("dupe", {
        messages: [{ content: "a", timestamp: "t1" }],
        epoch: 4,
      }),
    };
    await feed(frame);
    await flush(20);
    await feed(frame); // identical n + epoch: nothing changed
    await flush(20);

    const ws = FakeWebSocket.instances.at(-1)!;
    const anchors = sentFrames(ws).filter((f) => f.type === "sync_anchor");
    expect(anchors).toHaveLength(1);

    await resetAgent();
    vi.unstubAllGlobals();
  });
});

// ─── unmergeable suffix ──────────────────────────────────────────────────

describe("unmergeable suffix", () => {
  it("force-full re-attaches WITHOUT since (never paints a bare tail)", async () => {
    window.history.replaceState(null, "", "/?convo=unmergeable&profile=remote");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "unmergeable" });

    // No cached base: a suffix against n=3 cannot be proven locally.
    await feed({
      type: "state",
      state: wireState("unmergeable", {
        messages: [{ content: "tail", timestamp: "tX" }],
        epoch: 1,
      }),
      messages_from: 3,
    });
    await flush(60); // the restart lands a fresh socket

    expect(FakeWebSocket.instances.length).toBeGreaterThanOrEqual(2);
    const fresh = FakeWebSocket.instances.at(-1)!;
    const attach = sentFrames(fresh).find((f) => f.type === "attach");
    expect(attach).toBeDefined();
    expect(attach!.since).toBeUndefined();
    // No bare tail ever painted.
    const bareTail =
      conn!.state !== null &&
      conn!.state.chat.messages.length === 1 &&
      (conn!.state.chat.messages[0] as WireChatMessage).content === "tail";
    expect(bareTail).toBe(false);

    await resetAgent();
    vi.unstubAllGlobals();
  });
});