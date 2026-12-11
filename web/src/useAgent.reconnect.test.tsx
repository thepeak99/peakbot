// @vitest-environment jsdom
//
// Contract A — connection health / backoff (mobile remote outage).
//
// The architect-locked behaviour under test:
//   * `connected` is true iff the CURRENT socket received `attached` and has
//     not closed — a TCP/WS open alone is NOT connected.
//   * `onopen` must not clear an existing error nor reset the backoff.
//   * Failed attach attempts use delays 500, 1000, 2000, 4000, then an 8000
//     cap — with no reset on a local open. The OLD code reset the backoff on
//     every open, so a server that accepts the socket, answers an error and
//     closes (never `attached`) produced a ~2Hz reconnect storm with a
//     flapping connected/error state.
//   * Only an attach that SURVIVES `HEALTHY_DWELL_MS` (2000) resets the
//     backoff to 500; an attach that dies earlier keeps the ladder growing.
//     A healthy attach clears the error.
//   * `reconnect()` causes exactly one immediate attempt with the backoff
//     reset to 500.
//
// Harness: FakeWebSocket + fake timers, the useAgent.firstFrame /
// useAgent.t9 conventions. No network is touched.

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { useAgent, type AgentConnection } from "./useAgent";

// ─── fake WebSocket (useAgent.t9.test.tsx conventions) ──────────────────

class FakeWebSocket {
  static instances: FakeWebSocket[] = [];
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

// ─── mount plumbing ───────────────────────────────────────────────────────

let root: Root | null = null;
let container: HTMLDivElement | null = null;
let conn: AgentConnection | null = null;

function Harness() {
  conn = useAgent();
  return null;
}

/** The new `reconnect()` operation, read defensively so the RED failure is
 * the missing behaviour, not a type error. */
function reconnect(): void {
  const op = (conn as unknown as { reconnect?: () => void } | null)?.reconnect;
  if (typeof op !== "function") {
    throw new TypeError("useAgent exposes no reconnect() operation");
  }
  op!();
}

/** Flush the microtask queue (the fake socket's onopen/onclose hops, the
 * bounded cache-load race) inside `act`. */
async function flush(): Promise<void> {
  await act(async () => {
    for (let i = 0; i < 8; i++) await Promise.resolve();
  });
}

async function mountAgent(): Promise<void> {
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
  await act(async () => {
    root!.render(<Harness />);
  });
  await flush(); // the fake socket's onopen microtask
}

async function feed(frame: object): Promise<void> {
  const ws = FakeWebSocket.instances.at(-1)!;
  await act(async () => {
    ws.onmessage?.({ data: JSON.stringify(frame) });
  });
}

const latest = (): FakeWebSocket => FakeWebSocket.instances.at(-1)!;

/** Close the current socket and flush its onclose (which schedules the next
 * attempt). */
async function closeCurrent(): Promise<void> {
  await act(async () => {
    latest().close();
  });
  await flush();
}

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  FakeWebSocket.instances = [];
  conn = null;
  vi.stubGlobal("WebSocket", FakeWebSocket);
  vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));
  // Fake timers from the start: every reconnect delay in this file is
  // asserted. `toFake` leaves setInterval/queueMicrotask real, so the
  // watchdog tick and the fake socket's microtask hops keep working.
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

// ─── A1: connected is the ATTACH, not the open ───────────────────────────

describe("useAgent — connected means attached, not open", () => {
  it("open_without_attached_does_not_mark_connected", async () => {
    await mountAgent();
    expect(latest(), "the socket dialed and opened").toBeDefined();
    expect(conn!.connected, "an open without `attached` is NOT connected").toBe(false);
  });

  it("attached_marks_connected_and_close_unmarks_it", async () => {
    await mountAgent();
    await feed({ type: "attached", convo: "c1" });
    expect(conn!.connected, "`attached` marks the socket connected").toBe(true);
    await closeCurrent();
    expect(conn!.connected, "the close unmarks it").toBe(false);
  });
});

// ─── A2: onopen does not clear the error ──────────────────────────────────

describe("useAgent — onopen keeps the previous error", () => {
  it("onopen_does_not_clear_a_previous_error", async () => {
    await mountAgent();
    await feed({ type: "error", message: "remote down" });
    expect(conn!.error, "the error frame surfaces").toBe("remote down");

    await closeCurrent();
    await act(async () => {
      vi.advanceTimersByTime(500);
    });
    await flush();
    expect(FakeWebSocket.instances.length, "the backoff dialed a replacement").toBeGreaterThan(1);
    expect(conn!.error, "a local open does NOT clear the error").toBe("remote down");
  });
});

// ─── A3: the storm — repeated open/error/close WITHOUT attached ───────────

describe("useAgent — the reconnect ladder under a failing remote", () => {
  it("repeated_open_error_close_without_attached_follows_the_ladder_not_2hz", async () => {
    await mountAgent(); // dial #1

    // The failing cycle: the server accepts, answers an error, closes — no
    // `attached` ever. The attempts must space out 500, 1000, 2000, 4000,
    // 8000, 8000… The OLD code reset the backoff on every open, so every
    // cycle waited only 500 ms — the ~2Hz storm this test is named for.
    const ladder = [500, 1000, 2000, 4000, 8000, 8000];
    for (const [i, delay] of ladder.entries()) {
      await feed({ type: "error", message: "remote down" });
      await closeCurrent();
      expect(FakeWebSocket.instances.length, `no premature dial before ${delay}ms`).toBe(i + 1);
      await act(async () => {
        vi.advanceTimersByTime(delay - 1);
      });
      expect(
        FakeWebSocket.instances.length,
        `still no dial 1ms short of ${delay}ms`,
      ).toBe(i + 1);
      await act(async () => {
        vi.advanceTimersByTime(1);
      });
      await flush();
      expect(FakeWebSocket.instances.length, `the ladder dials after ${delay}ms`).toBe(i + 2);
    }
  });

  it("the_storm_does_not_flap_connected_through_repeated_opens", async () => {
    await mountAgent();
    await feed({ type: "error", message: "remote down" });
    await closeCurrent();
    await act(async () => {
      vi.advanceTimersByTime(500); // ladder step 1
    });
    await flush();
    // Every open in this storm lacks `attached`: connected must stay false
    // through ALL of them (the old code flapped it true on each open).
    for (const delay of [1000, 2000, 4000]) {
      await feed({ type: "error", message: "remote down" });
      await closeCurrent();
      await act(async () => {
        vi.advanceTimersByTime(delay);
      });
      await flush();
      expect(conn!.connected, `open without attached stays not-connected`).toBe(false);
    }
  });
});

// ─── A4: the healthy dwell (HEALTHY_DWELL_MS = 2000) ──────────────────────

describe("useAgent — only a HEALTHY attach resets the ladder", () => {
  it("attach_surviving_2000ms_resets_the_backoff_to_500", async () => {
    await mountAgent();
    // Grow the ladder first: two failed cycles put the next delay at 2000.
    await feed({ type: "error", message: "remote down" });
    await closeCurrent();
    await act(async () => {
      vi.advanceTimersByTime(500);
    });
    await flush();
    await feed({ type: "error", message: "remote down" });
    await closeCurrent();
    await act(async () => {
      vi.advanceTimersByTime(1000);
    });
    await flush();
    expect(FakeWebSocket.instances.length, "dial #3").toBe(3);

    // This attach SURVIVES the dwell, then the pipe dies anyway.
    await feed({ type: "attached", convo: "c1" });
    await act(async () => {
      vi.advanceTimersByTime(2000); // the dwell elapses → healthy
    });
    await closeCurrent();

    // The reset: the NEXT attempt waits the base 500 ms, not the grown 2000.
    await act(async () => {
      vi.advanceTimersByTime(499);
    });
    expect(FakeWebSocket.instances.length, "no dial before 500ms").toBe(3);
    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    await flush();
    expect(FakeWebSocket.instances.length, "the reset ladder dials at 500ms").toBe(4);
  });

  it("attach_dying_before_2000ms_keeps_the_ladder_growing", async () => {
    await mountAgent();
    await feed({ type: "error", message: "remote down" });
    await closeCurrent();
    await act(async () => {
      vi.advanceTimersByTime(500);
    });
    await flush();
    expect(FakeWebSocket.instances.length, "dial #2").toBe(2);

    // This attach dies BEFORE the dwell elapses: not healthy — the ladder
    // keeps growing (the old code reset it to 500 on the open instead).
    await feed({ type: "attached", convo: "c1" });
    await act(async () => {
      vi.advanceTimersByTime(1999); // 1ms short of the dwell
    });
    await closeCurrent();

    await act(async () => {
      vi.advanceTimersByTime(999);
    });
    expect(FakeWebSocket.instances.length, "no dial before 1000ms").toBe(2);
    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    await flush();
    expect(FakeWebSocket.instances.length, "the grown ladder dials at 1000ms").toBe(3);
  });

  it("an_attach_that_survives_the_dwell_clears_the_error", async () => {
    await mountAgent();
    await feed({ type: "error", message: "remote down" });
    await closeCurrent();
    await act(async () => {
      vi.advanceTimersByTime(500);
    });
    await flush();
    expect(conn!.error, "the error survives the failed cycle").toBe("remote down");

    await feed({ type: "attached", convo: "c1" });
    await act(async () => {
      vi.advanceTimersByTime(2000); // the attach proves healthy
    });
    expect(conn!.error, "the healthy attach clears the error").toBe(null);
  });
});

// ─── A5: reconnect() — exactly one immediate attempt, ladder reset ────────

describe("useAgent — the reconnect() operation", () => {
  it("reconnect_causes_exactly_one_immediate_attempt", async () => {
    await mountAgent();
    await feed({ type: "error", message: "remote down" });
    await closeCurrent();

    const before = FakeWebSocket.instances.length;
    await act(async () => {
      reconnect();
    });
    await flush();
    expect(
      FakeWebSocket.instances.length,
      "exactly one new socket, with NO timer advance",
    ).toBe(before + 1);

    // No storm: after the immediate attempt fails, the ladder starts over.
    await feed({ type: "error", message: "remote down" });
    await closeCurrent();
    await act(async () => {
      vi.advanceTimersByTime(499);
    });
    expect(FakeWebSocket.instances.length, "no dial before 500ms after the failure").toBe(
      before + 1,
    );
    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    await flush();
    expect(FakeWebSocket.instances.length, "the reset ladder dials at 500ms").toBe(before + 2);
  });

  it("reconnect_after_a_grown_ladder_resets_it_to_500", async () => {
    await mountAgent();
    await feed({ type: "error", message: "remote down" });
    await closeCurrent();
    await act(async () => {
      vi.advanceTimersByTime(500); // dial #2 (step 500 done, next step 1000)
    });
    await flush();
    await feed({ type: "error", message: "remote down" });
    await closeCurrent(); // a pending 1000 ms timer is now armed

    await act(async () => {
      reconnect();
    });
    await flush();

    // The manual reconnect superseded the pending timer: the NEXT failure
    // waits the base 500 ms, not the grown 1000.
    await feed({ type: "error", message: "remote down" });
    await closeCurrent();
    await act(async () => {
      vi.advanceTimersByTime(499);
    });
    expect(FakeWebSocket.instances.length, "no dial before 500ms").toBe(3);
    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    await flush();
    expect(FakeWebSocket.instances.length, "the reset ladder dials at 500ms").toBe(4);
  });
});