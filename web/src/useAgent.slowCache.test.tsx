// @vitest-environment jsdom
//
// C7 — the bounded 250 ms cache-load seam (locked design):
//   • A SLOW cache read must not hold the socket: the attach goes out
//     within the budget WITHOUT `since`, and the UI shows no error.
//   • A full frame then re-anchors (announced by C2 — consolidated).
//   • A LATE cache read can never overwrite live content.
//
// The cache is mocked here (never-resolving `getOpenedContent`) because the
// question is about the seam's bound, not IndexedDB behaviour.

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { useAgent } from "./useAgent";

// ─── mocked shared cache with a controllable getOpenedContent ───────────

type HitResolver = (value: { state: Record<string, unknown> } | null) => void;

const slowCache = {
  getOpenedContent: vi.fn(
    () =>
      new Promise<{ state: Record<string, unknown> } | null>((resolve) => {
        resolveHit = resolve;
      }),
  ),
  saveOpenedContent: vi.fn(() => Promise.resolve()),
  listOrigins: vi.fn(() => Promise.resolve([])),
  getOriginList: vi.fn(() => Promise.resolve(null)),
  saveOriginList: vi.fn(() => Promise.resolve()),
  clearOrigin: vi.fn(() => Promise.resolve()),
  saveAuthenticatedRoster: vi.fn(() => Promise.resolve()),
  getAuthenticatedRoster: vi.fn(() => Promise.resolve(null)),
  clearOriginContent: vi.fn(() => Promise.resolve()),
  purgeOrigin: vi.fn(() => Promise.resolve()),
  purgeCloud: vi.fn(() => Promise.resolve()),
  close: vi.fn(() => Promise.resolve()),
};
let resolveHit: HitResolver = () => {};

vi.mock("./conversationCache", () => ({
  getSharedConversationCache: () => Promise.resolve(slowCache),
}));

// ─── fake WebSocket ──────────────────────────────────────────────────────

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

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  localStorage.clear();
  window.history.replaceState(null, "", "/");
  FakeWebSocket.instances = [];
  vi.clearAllMocks();
  resolveHit = () => {};
});

afterEach(() => {
  FakeWebSocket.instances = [];
});

function stateFrame(convoId: string, content: string) {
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
let conn:
  | { loadError: boolean; state: { chat: { messages: { content: string }[] } } | null }
  | null = null;

function Harness() {
  // Only `state` matters here; the loose type keeps the fixture small.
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

describe("bounded cache-load seam", () => {
  it("attaches within the budget WITHOUT since when the cache read is slow", async () => {
    window.history.replaceState(null, "", "/?convo=slow&profile=remote");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    // The cache never resolves on its own; the 250 ms bound must fire.
    await flush(320);

    const ws = FakeWebSocket.instances.at(-1)!;
    const attach = ws.sent.map((s) => JSON.parse(s)).find((f) => f.type === "attach");
    expect(attach).toBeDefined();
    expect(attach.since).toBeUndefined(); // slow read: no proof, no since
    // No error surfaced: the seam degrades to a full attach, not a failure.
    expect(conn!.loadError).toBe(false);
    expect(conn!.state).toBeNull(); // nothing painted yet — and no error path

    await act(async () => root?.unmount());
    root = null;
    container?.remove();
    container = null;
    vi.unstubAllGlobals();
  });

  it("a late cache read never overwrites live content", async () => {
    window.history.replaceState(null, "", "/?convo=late&profile=remote");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "late" });
    await feed({ type: "state", state: stateFrame("late", "live-content") });
    await flush(20);
    expect(conn!.state!.chat.messages[0].content).toBe("live-content");

    // The slow cache read lands AFTER the live frame: it must lose.
    await act(async () => {
      resolveHit({ state: stateFrame("late", "cached-content") as unknown as Record<string, unknown> });
      await Promise.resolve();
    });
    await flush(30);
    expect(conn!.state!.chat.messages[0].content).toBe("live-content");

    await act(async () => root?.unmount());
    root = null;
    container?.remove();
    container = null;
    vi.unstubAllGlobals();
  });
});