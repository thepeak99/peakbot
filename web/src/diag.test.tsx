// @vitest-environment jsdom
//
// C9 — `diag(level, event, flat scalar context)` emits ONE structured
// console call (no analytics), and the captured logs never contain
// message bodies, tokens or cursor timestamps.
//
// Compile-RED until `./diag` exists. The level→console-method mapping is
// deliberately NOT pinned here (design ambiguity): every console method is
// captured and the assertions count/scan across all of them.

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { indexedDB as fakeIndexedDB } from "fake-indexeddb";
import { diag } from "./diag";
import { useAgent } from "./useAgent";

const CONSOLE_METHODS = ["log", "info", "warn", "error", "debug"] as const;

/** Capture every console call made while `body` runs. */
async function captureConsole(body: () => Promise<void> | void): Promise<unknown[][]> {
  const calls: unknown[][] = [];
  const sink = console as unknown as Record<string, (...args: unknown[]) => void>;
  const originals = CONSOLE_METHODS.map((m) => [m, sink[m]] as const);
  for (const m of CONSOLE_METHODS) {
    sink[m] = (...args: unknown[]) => {
      calls.push(args);
    };
  }
  try {
    await body();
  } finally {
    for (const [m, fn] of originals) sink[m] = fn;
  }
  return calls;
}

const serialized = (calls: unknown[][]): string => JSON.stringify(calls);

// ─── pure: one structured call per event ────────────────────────────────

describe("diag", () => {
  it("emits exactly ONE console call per event, carrying event + flat scalars", async () => {
    const calls = await captureConsole(() => {
      diag("error", "load.error", { convo: "c1", epoch: 3 });
    });
    expect(calls).toHaveLength(1);
    const text = JSON.stringify(calls[0]);
    expect(text).toContain("load.error");
    expect(text).toContain("c1");
    expect(text).toContain("3");
  });

  it("emits one call per event across repeated events (no batching, no analytics)", async () => {
    const calls = await captureConsole(() => {
      diag("info", "load.recovered", { n: 2 });
      diag("warn", "socket.closed", { reason: "unintentional" });
      diag("info", "load.recovered", { n: 5 });
    });
    expect(calls).toHaveLength(3);
    const text = serialized(calls);
    expect(text).toContain("load.recovered");
    expect(text).toContain("socket.closed");
  });

  it("works with no context at all", async () => {
    const calls = await captureConsole(() => {
      diag("info", "load.recovered");
    });
    expect(calls).toHaveLength(1);
    expect(serialized(calls)).toContain("load.recovered");
  });
});

// ─── integration: redaction of bodies, tokens and cursor timestamps ─────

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

const BODY_MARKER = "SECRET-BODY-MARKER-42";
const RAW_TS = "2026-11-25T19:00:00.123456789+01:00";
const TOKEN = "tok-super-secret";

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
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

function stateFrame(convoId: string) {
  return {
    chat: {
      messages: [{ role: "user", content: BODY_MARKER, timestamp: RAW_TS }],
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

describe("diag redaction (integration)", () => {
  it("captures load.error/load.recovered and leaks no body, token or cursor timestamp", async () => {
    window.history.replaceState(null, "", `/?convo=redact&profile=remote&token=${TOKEN}`);
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));

    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);

    const calls = await captureConsole(async () => {
      await act(async () => {
        root!.render(<Harness />);
      });
      await act(async () => {
        await Promise.resolve();
      });
      const ws = FakeWebSocket.instances.at(-1)!;
      await act(async () => {
        ws.onmessage?.({ data: JSON.stringify({ type: "attached", convo: "redact" }) });
      });
      await act(async () => {
        ws.onmessage?.({ data: JSON.stringify({ type: "error", message: "remote exploded" }) });
      });
      await act(async () => {
        await new Promise((r) => setTimeout(r, 20));
      });
      await act(async () => {
        ws.onmessage?.({ data: JSON.stringify({ type: "state", state: stateFrame("redact") }) });
      });
      await act(async () => {
        await new Promise((r) => setTimeout(r, 20));
      });
    });

    const text = serialized(calls);
    // Both lifecycle events are logged, as flat structured context.
    expect(text).toContain("load.error");
    expect(text).toContain("load.recovered");
    // USER DIAGNOSTICS redaction: bodies, tokens and cursor timestamps
    // never reach the console.
    expect(text).not.toContain(BODY_MARKER);
    expect(text).not.toContain(TOKEN);
    expect(text).not.toContain(RAW_TS);

    await act(async () => root?.unmount());
    root = null;
    container?.remove();
    container = null;
    vi.unstubAllGlobals();
  });
});

function Harness() {
  useAgent();
  return null;
}