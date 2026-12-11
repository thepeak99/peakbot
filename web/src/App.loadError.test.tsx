// @vitest-environment jsdom
//
// C8 (App half) — the visible banner (locked design):
//   • `data-testid="conversation-load-error"`, `role="alert"`, in the
//     existing App banner slot;
//   • text is EXACTLY the generic copy — no server detail, no route, no
//     cursor timestamp (those live in the console);
//   • shown for an error frame or an unintentional close before content on
//     a bound convo; cleared by the first live frame or a rebind;
//   • a fresh null-convo error shows NO banner.

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { indexedDB as fakeIndexedDB } from "fake-indexeddb";
import { App } from "./App";
import type { AppState } from "./state";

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
  // jsdom has no ResizeObserver (Transcript observes its scroll section);
  // the live-frame tests render a transcript and would throw without it.
  (window as unknown as { ResizeObserver?: unknown }).ResizeObserver ??= class {
    observe(): void {}
    unobserve(): void {}
    disconnect(): void {}
  };
});

beforeEach(() => {
  Object.defineProperty(globalThis, "indexedDB", {
    value: fakeIndexedDB,
    writable: true,
    configurable: true,
  });
  localStorage.clear();
  window.history.replaceState(null, "", "/");
  FakeWebSocket.instances = [];
});

afterEach(() => {
  FakeWebSocket.instances = [];
});

const RAW_TS = "2026-11-25T19:00:00.123456789+01:00";

function stateFrame(id: string, content: string, epoch = 1): AppState {
  return {
    chat: {
      messages: [{ role: "user", content, timestamp: RAW_TS }],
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
    conversation: { id, name: "test" },
    history_epoch: epoch,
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
    welcome: null,
    catalog: [],
    selection: { profile: "remote", agent: "agent" },
    profile_pinned: false,
    settings_available: true,
  } as unknown as AppState;
}

let root: Root | null = null;
let host: HTMLElement;

async function mount(): Promise<void> {
  host = document.createElement("div");
  document.body.appendChild(host);
  await act(async () => {
    root = createRoot(host);
    root.render(<App />);
  });
  await flush();
}

function unmount(): void {
  act(() => root?.unmount());
  root = null;
  host?.remove();
}

async function flush(ms = 0): Promise<void> {
  for (let i = 0; i < 4; i++) {
    await act(async () => {
      await Promise.resolve();
      await new Promise((r) => setTimeout(r, i === 0 ? ms : 0));
    });
  }
}

async function feed(frame: object): Promise<void> {
  const ws = FakeWebSocket.instances.at(-1)!;
  await act(async () => {
    ws.onmessage?.({ data: JSON.stringify(frame) });
  });
}

const banner = (): HTMLElement | null =>
  host.querySelector('[data-testid="conversation-load-error"]');

describe("conversation-load-error banner", () => {
  it("shows EXACTLY the generic copy for an error frame — no server detail, route or cursor", async () => {
    window.history.replaceState(null, "", "/?convo=b1&profile=remote-one&token=tok-secret");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mount();
    await feed({ type: "attached", convo: "b1" });
    await feed({ type: "error", message: "ECONNREFUSED 10.2.0.48:7823 (remote-one)" });
    await flush();

    const el = banner();
    expect(el).not.toBeNull();
    expect(el!.getAttribute("role")).toBe("alert");
    expect(el!.textContent).toBe("Couldn't load this conversation");
    // USER DIAGNOSTICS: nothing actionable leaks into the visible UI.
    expect(el!.textContent).not.toContain("ECONNREFUSED");
    expect(el!.textContent).not.toContain("10.2.0.48");
    expect(el!.textContent).not.toContain("remote-one");
    expect(el!.textContent).not.toContain(RAW_TS);

    unmount();
    vi.unstubAllGlobals();
  });

  it("clears on the first live frame and never appears for a cache miss or compaction", async () => {
    window.history.replaceState(null, "", "/?convo=b2&profile=remote-one");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mount();
    // Cache miss + no error: no banner.
    expect(banner()).toBeNull();
    await feed({ type: "attached", convo: "b2" });
    await feed({ type: "error", message: "boom" });
    await flush();
    expect(banner()).not.toBeNull();
    // First live frame clears it…
    await feed({ type: "state", state: stateFrame("b2", "hello", 1) });
    await flush();
    expect(banner()).toBeNull();
    // …and a compaction (epoch-bumped full frame) is not an error either.
    await feed({ type: "state", state: stateFrame("b2", "compacted", 2) });
    await flush();
    expect(banner()).toBeNull();

    unmount();
    vi.unstubAllGlobals();
  });

  it("clears on a rebind", async () => {
    window.history.replaceState(null, "", "/?convo=b3&profile=remote-one");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mount();
    await feed({ type: "attached", convo: "b3" });
    await feed({ type: "error", message: "boom" });
    await flush();
    expect(banner()).not.toBeNull();
    await feed({ type: "attached", convo: "b3-fresh" });
    await flush();
    expect(banner()).toBeNull();

    unmount();
    vi.unstubAllGlobals();
  });

  it("generic → live recovery leaves NO raw error text behind", async () => {
    // Regression: the pre-content error's raw message outlived the generic
    // banner — recovery cleared `loadError` but not `error`, so the raw
    // internal text reappeared until the next onopen/rebind.
    window.history.replaceState(null, "", "/?convo=b6&profile=remote-one");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mount();
    await feed({ type: "attached", convo: "b6" });
    await feed({ type: "error", message: "ECONNREFUSED 10.2.0.48:7823 (remote-one)" });
    await flush();
    // While the failure is live: the generic copy only, never the raw text.
    expect(banner()!.textContent).toBe("Couldn't load this conversation");
    expect(host.textContent).not.toContain("ECONNREFUSED");

    // Live recovery clears the generic banner — and the raw text must not
    // reappear in its place.
    await feed({ type: "state", state: stateFrame("b6", "back", 1) });
    await flush();
    expect(banner()).toBeNull();
    expect(host.textContent).not.toContain("ECONNREFUSED");
    expect(host.textContent).not.toContain("10.2.0.48");
    expect(host.textContent).not.toContain("remote-one");

    unmount();
    vi.unstubAllGlobals();
  });

  it("shows for an unintentional socket close before content, cleared by live recovery", async () => {
    window.history.replaceState(null, "", "/?convo=b4&profile=remote-one");
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mount();
    await feed({ type: "attached", convo: "b4" });
    act(() => FakeWebSocket.instances.at(-1)!.close());
    await flush();
    expect(banner()).not.toBeNull();
    expect(banner()!.textContent).toBe("Couldn't load this conversation");

    await flush(700); // reconnect
    const fresh = FakeWebSocket.instances.at(-1)!;
    await act(async () => {
      fresh.onmessage?.({ data: JSON.stringify({ type: "state", state: stateFrame("b4", "back") }) });
    });
    await flush();
    expect(banner()).toBeNull();

    unmount();
    vi.unstubAllGlobals();
  });

  it("shows NO banner for an error on a fresh null-convo chat", async () => {
    window.history.replaceState(null, "", "/"); // no ?convo=
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    await mount();
    await feed({ type: "error", message: "boom" });
    await flush();
    expect(banner()).toBeNull();

    unmount();
    vi.unstubAllGlobals();
  });
});