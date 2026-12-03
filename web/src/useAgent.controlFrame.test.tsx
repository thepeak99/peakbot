// @vitest-environment jsdom
//
// Tests for the held-control-frame contract in useAgent.ts (fix/stop-reliability).
//
// Written FIRST, expected to be RED until `send` holds ONLY the three control
// frames (`stop`, `pause`, `resume`) while the WebSocket is not OPEN, and
// flushes the newest one once the server answers `attached`.
//
// Contract (locked):
//   - While the socket is not OPEN, `send({type:'stop'|'pause'|'resume'})` is
//     held instead of dropped. Every other inbound frame (prompt, message,
//     slash-command frame, …) is never held.
//   - The newest control wins: stop then pause while down flushes only pause.
//   - The held control is flushed exactly once after `attached`, then cleared
//     (a second `attached` must not resend it).
//   - `switchConvo` drops a held control — a verb can never ride into a
//     conversation the user did not ask for.
//   - A control sent while the socket IS OPEN is sent immediately.
//
// Harness modeled on `useAgent.firstFrame.test.tsx` (FakeWebSocket replaces
// the global; fake timers drive the deterministic reconnect). No network.

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { useAgent, type AgentConnection } from "./useAgent";
import type { InboundMessage } from "./state";

// ─── fake WebSocket (useAgent.firstFrame.test.tsx conventions) ─────────────

class FakeWebSocket {
  static instances: FakeWebSocket[] = [];
  // The real constructor's readyState constants are what useAgent compares
  // against (`ws.readyState === WebSocket.OPEN`); a stubbed global must carry
  // them too or every send silently drops.
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  url: string;
  readyState = 1; // OPEN, like the real socket once `onopen` has fired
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

// ─── frame helpers ────────────────────────────────────────────────────────

const framesOf = (ws: FakeWebSocket): object[] => ws.sent.map((s) => JSON.parse(s));
const countOf = (ws: FakeWebSocket, frame: object): number =>
  framesOf(ws).filter((f) => JSON.stringify(f) === JSON.stringify(frame)).length;
const typeCount = (ws: FakeWebSocket, type: string): number =>
  framesOf(ws).filter((f) => (f as { type?: string }).type === type).length;

// ─── mount plumbing ──────────────────────────────────────────────────────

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
  // Flush the fake socket's onopen microtask (the attach frame is sent in it).
  await act(async () => {
    await Promise.resolve();
  });
}

async function feed(frame: object): Promise<void> {
  const ws = FakeWebSocket.instances.at(-1)!;
  await act(async () => {
    ws.onmessage?.({ data: JSON.stringify(frame) });
  });
}

/** Fully tear down the current mount so one test can run two independent
 *  sessions (the control + treatment of the switchConvo case). */
async function resetAgent(): Promise<void> {
  act(() => {
    root?.unmount();
  });
  root = null;
  container?.remove();
  container = null;
  FakeWebSocket.instances = [];
  conn = null;
}

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  FakeWebSocket.instances = [];
  conn = null;
  vi.stubGlobal("WebSocket", FakeWebSocket);
  vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
});

afterEach(() => {
  act(() => {
    root?.unmount();
  });
  root = null;
  container?.remove();
  container = null;
  vi.useRealTimers();
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", "/");
});

const CONVO = "88888888-8888-8888-8888-888888888888";
const STOP: InboundMessage = { type: "stop" };
const PAUSE: InboundMessage = { type: "pause" };
const RESUME: InboundMessage = { type: "resume" };

// Seed `?convo=` with a real id so a busy session is bound to a non-null
// convo before the tests start.
async function mountOn(convo: string): Promise<void> {
  window.history.replaceState(null, "", `/?convo=${convo}`);
  await mountAgent();
  await feed({ type: "attached", convo });
}

/** Drop the live socket, leaving the reconnect backoff timer armed. */
async function goDown(): Promise<FakeWebSocket> {
  const ws = FakeWebSocket.instances.at(-1)!;
  await act(async () => {
    ws.close();
  });
  return ws;
}

/** Let the backoff fire and the fresh socket open (its attach frame is sent). */
async function reconnect(): Promise<FakeWebSocket> {
  await act(async () => {
    vi.advanceTimersByTime(600);
    await Promise.resolve();
  });
  return FakeWebSocket.instances.at(-1)!;
}

// ─── control while OPEN ──────────────────────────────────────────────────

describe("useAgent — control frames while the socket is OPEN", () => {
  it("stop, pause and resume are sent immediately", async () => {
    await mountOn(CONVO);
    const ws = FakeWebSocket.instances.at(-1)!;

    await act(async () => {
      conn!.send(STOP);
      conn!.send(PAUSE);
      conn!.send(RESUME);
    });

    expect(countOf(ws, STOP), "stop sent immediately while OPEN").toBe(1);
    expect(countOf(ws, PAUSE), "pause sent immediately while OPEN").toBe(1);
    expect(countOf(ws, RESUME), "resume sent immediately while OPEN").toBe(1);
  });
});

// ─── held control ────────────────────────────────────────────────────────

describe("useAgent — a control frame sent while down is held", () => {
  it("stop is held while down and flushed exactly once after attached", async () => {
    await mountOn(CONVO);
    const down = await goDown();

    await act(async () => {
      conn!.send(STOP);
    });
    expect(
      countOf(down, STOP),
      "a control sent to a non-OPEN socket must not be written to it",
    ).toBe(0);

    const up = await reconnect();
    // The held frame must NOT ride `onopen`; only the attach frame is sent.
    expect(framesOf(up), "only the attach frame is sent on open").toEqual([
      { type: "attach", convo: CONVO },
    ]);
    expect(countOf(up, STOP), "no held frame before attached").toBe(0);

    await feed({ type: "attached", convo: CONVO });
    expect(countOf(up, STOP), "the held stop is flushed on attached").toBe(1);

    // A second `attached` must not resend it (the ref was cleared).
    await feed({ type: "attached", convo: CONVO });
    expect(countOf(up, STOP), "no resend on a second attached").toBe(1);
  });

  it("the newest control wins while down: stop then pause flushes only pause", async () => {
    await mountOn(CONVO);
    await goDown();

    await act(async () => {
      conn!.send(STOP);
      conn!.send(PAUSE);
    });

    const up = await reconnect();
    await feed({ type: "attached", convo: CONVO });

    expect(countOf(up, STOP), "the superseded stop is dropped").toBe(0);
    expect(countOf(up, PAUSE), "the newest control is flushed").toBe(1);
  });

  it("resume is held too (the third control frame)", async () => {
    await mountOn(CONVO);
    await goDown();

    await act(async () => {
      conn!.send(RESUME);
    });

    const up = await reconnect();
    await feed({ type: "attached", convo: CONVO });
    expect(countOf(up, RESUME)).toBe(1);
  });
});

// ─── non-control frames are never held ───────────────────────────────────

describe("useAgent — non-control frames sent while down are dropped", () => {
  it("a prompt/send_message frame is not held and never reaches the next attach", async () => {
    await mountOn(CONVO);
    await goDown();

    await act(async () => {
      conn!.send({ type: "send_message", text: "while down" });
    });

    const up = await reconnect();
    await feed({ type: "attached", convo: CONVO });

    expect(
      typeCount(up, "send_message"),
      "a prompt sent while down must not be replayed later",
    ).toBe(0);
  });
});

// ─── switchConvo drops a held control ────────────────────────────────────

describe("useAgent — switchConvo drops a held control", () => {
  it("a held stop never rides into a different conversation", async () => {
    // CONTROL: the same held stop DOES flush on its own attach when no
    // switch intervenes. Makes the treatment below discriminating (RED until
    // control frames are held at all).
    await mountOn(CONVO);
    await goDown();
    await act(async () => {
      conn!.send(STOP);
    });
    const controlUp = await reconnect();
    await feed({ type: "attached", convo: CONVO });
    expect(
      countOf(controlUp, STOP),
      "control: a held stop flushes on its own attach",
    ).toBe(1);
    await resetAgent();

    // TREATMENT: the user picks another conversation before the held stop
    // flushes; switchConvo must drop it.
    await mountOn(CONVO);
    await goDown();
    await act(async () => {
      conn!.send(STOP);
    });

    await act(async () => {
      conn!.switchConvo("other-id");
      await Promise.resolve(); // the fresh socket's onopen microtask
    });

    const up = FakeWebSocket.instances.at(-1)!;
    expect(framesOf(up), "the switch attaches to the target").toEqual([
      { type: "attach", convo: "other-id" },
    ]);

    await feed({ type: "attached", convo: "other-id" });
    expect(
      countOf(up, STOP),
      "a held control is dropped by switchConvo, never delivered to another convo",
    ).toBe(0);
  });
});
