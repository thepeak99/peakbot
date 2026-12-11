// @vitest-environment jsdom
//
// C3 (integration half) — the ADOPTED remote route is used for cache
// read/write, the URL and the subsequent attach; a known route is never
// overwritten; a local/global selection stays null and uncached.
//
// The route resolution itself is pinned by state.route.test.ts; this file
// pins that useAgent ACTS on it: a state frame whose selection is a remote
// profile turns a null URL route into that route for everything downstream.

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

/** A wire state frame carrying the catalog + selection a route resolves from. */
function stateFrame(
  convoId: string,
  selectionProfile: string,
  profileOrigin: "remote" | "global",
  machine: string | null,
) {
  return {
    chat: { messages: [], auto_scroll: false, scroll_offset: 0 },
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
    catalog: [
      {
        name: selectionProfile,
        origin: profileOrigin,
        overrides_global: false,
        agents: [{ name: "agent", model: "m", subagents: [] }],
        machine,
      },
    ],
    selection: { profile: selectionProfile, agent: "agent" },
    profile_pinned: false,
    settings_available: true,
  };
}

function sentFrames(ws: FakeWebSocket): Record<string, unknown>[] {
  return ws.sent.map((s) => JSON.parse(s) as Record<string, unknown>);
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

describe("null URL route adopts a remote selection", () => {
  it("writes the cache under the resolved route, updates the URL and the next attach", async () => {
    // NO ?profile= in the URL — the route must be adopted from the frame.
    window.history.replaceState(null, "", "/?convo=adopt-me");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "adopt-me" });
    await feed({
      type: "state",
      state: stateFrame("adopt-me", "remote-one", "remote", "http://remote.example.com"),
    });
    await flush(50);

    // Cache write uses the RESOLVED route, not null.
    const hit = await cache!.getOpenedContent("remote-one", "adopt-me");
    expect(hit).not.toBeNull();
    // The null-route probe finds nothing: the entry lives under the route.
    expect(await cache!.getOpenedContent(null, "adopt-me")).toBeNull();

    // The URL adopts the resolved route too.
    expect(new URLSearchParams(window.location.search).get("profile")).toBe("remote-one");

    // A subsequent attach (reconnect) carries the adopted route.
    const ws = FakeWebSocket.instances.at(-1)!;
    act(() => ws.close());
    await flush(700); // capped backoff reconnect (<= 500 ms) + onopen
    const fresh = FakeWebSocket.instances.at(-1)!;
    const attach = sentFrames(fresh).find((f) => f.type === "attach");
    expect(attach).toBeDefined();
    expect(attach!.profile).toBe("remote-one");

    await resetAgent();
    vi.unstubAllGlobals();
  });
});

describe("local/global selection stays null and uncached", () => {
  it("a global selection is not adopted, not URL'd and not cached", async () => {
    window.history.replaceState(null, "", "/?convo=local-convo");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "local-convo" });
    await feed({ type: "state", state: stateFrame("local-convo", "home", "global", null) });
    await flush(50);

    expect(new URLSearchParams(window.location.search).get("profile")).toBeNull();
    expect(await cache!.getOpenedContent("home", "local-convo")).toBeNull();
    expect(await cache!.getOpenedContent(null, "local-convo")).toBeNull();

    await resetAgent();
    vi.unstubAllGlobals();
  });
});

describe("a known route is never overwritten", () => {
  it("a URL-pinned global route survives a remote selection frame", async () => {
    window.history.replaceState(null, "", "/?convo=pinned&profile=home");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mountAgent();
    await feed({ type: "attached", convo: "pinned" });
    await feed({
      type: "state",
      state: stateFrame("pinned", "remote-one", "remote", "http://remote.example.com"),
    });
    await flush(50);

    // Cache write uses the KNOWN route ("home"), not the selection's.
    expect(await cache!.getOpenedContent("home", "pinned")).not.toBeNull();
    expect(await cache!.getOpenedContent("remote-one", "pinned")).toBeNull();

    // The reconnect attach keeps the known route.
    const ws = FakeWebSocket.instances.at(-1)!;
    act(() => ws.close());
    await flush(700);
    const fresh = FakeWebSocket.instances.at(-1)!;
    const attach = sentFrames(fresh).find((f) => f.type === "attach");
    expect(attach!.profile).toBe("home");

    await resetAgent();
    vi.unstubAllGlobals();
  });
});