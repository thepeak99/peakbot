// @vitest-environment jsdom
//
// Contract B — mobile list fallback (useMobileChats).
//
//   * EVERY list-refresh trigger (entering Chats, the connect edge,
//     returning to the foreground, the attached turn ending) funnels
//     through a 500ms minimum-gap coalescer: four triggers inside 500ms
//     produce ONE request; triggers 600ms apart produce two. The outage
//     storm fired all four within one tick — the old code sent four
//     immediate requests.
//   * A remote/cloud route with `state: null` + an error must NOT invoke
//     switchConvo or show the refused-resume notice (the one-shot
//     fallback is for LOCAL routes only — locked by the existing P5).
//   * A route error settles the list's loading state instead of leaving
//     the spinner up indefinitely.
//
// Harness: useMobileChats.test.tsx conventions (StubAgent + raw DOM).

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { useMobileChats } from "./useMobileChats";
import { markLandOnChats, clearLandOnChats } from "./mobileStorage";
import type { AgentConnection } from "./useAgent";
import type { ConversationSummary } from "./state";

// ─── stub agent (useMobileChats.test.tsx conventions) ─────────────────────

interface StubAgent {
  connected: boolean;
  state: { is_running: boolean } | null;
  models: unknown[];
  activeAlias: string;
  conversations: ConversationSummary[];
  conversationsError: string | null;
  commands: unknown[];
  dirListing: null;
  recentDirs: string[];
  error: string | null;
  send: ReturnType<typeof vi.fn>;
  convo: string | null;
  switchConvo: ReturnType<typeof vi.fn>;
}

function makeAgent(over: Partial<StubAgent> = {}): StubAgent {
  return {
    connected: true,
    state: { is_running: false },
    models: [],
    activeAlias: "gpt",
    conversations: [],
    conversationsError: null,
    commands: [],
    dirListing: null,
    recentDirs: [],
    error: null,
    send: vi.fn(),
    convo: null,
    switchConvo: vi.fn(),
    ...over,
  };
}

// ─── harness ───────────────────────────────────────────────────────────────

let api: unknown;
let container: HTMLDivElement | null = null;
let root: Root | null = null;

function Harness({ agent, onNotice }: { agent: StubAgent; onNotice: (m: string) => void }) {
  api = useMobileChats(agent as unknown as AgentConnection, onNotice);
  return null;
}

async function renderHook(agent: StubAgent, onNotice: (m: string) => void): Promise<void> {
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container!);
  await act(async () => {
    root!.render(<Harness agent={agent} onNotice={onNotice} />);
  });
}

async function rerender(agent: StubAgent, onNotice: (m: string) => void): Promise<void> {
  await act(async () => {
    root!.render(<Harness agent={agent} onNotice={onNotice} />);
  });
}

const listRequests = (agent: StubAgent): number =>
  agent.send.mock.calls.filter(([m]) => (m as { type: string }).type === "request_conversations").length;

/** The app's established foreground signal (P12 idiom). */
async function foreground(): Promise<void> {
  Object.defineProperty(document, "hidden", { value: false, configurable: true });
  await act(async () => {
    document.dispatchEvent(new Event("visibilitychange"));
  });
}

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  // Force the mobile shell so useMobileChats is enabled.
  (globalThis as { peakbotShell?: unknown }).peakbotShell = "mobile";
  clearLandOnChats(window.sessionStorage);
  window.history.replaceState(null, "", "/");
});

afterEach(() => {
  act(() => root?.unmount());
  root = null;
  container?.remove();
  container = null;
  delete (globalThis as { peakbotShell?: unknown }).peakbotShell;
  window.history.replaceState(null, "", "/");
});

// ─── B1: the 500ms minimum-gap coalescer ──────────────────────────────────

describe("useMobileChats — list-refresh coalescer", () => {
  it("four_triggers_inside_500ms_produce_one_list_request", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    // Land on the Chats screen via the marker: trigger #1 fires from the
    // mount effect.
    markLandOnChats(window.sessionStorage);
    const agent = makeAgent({ convo: "c1" });
    await renderHook(agent, vi.fn());

    // Trigger #2: the connect edge, while the list is on screen.
    agent.connected = false;
    await rerender(agent, vi.fn());
    agent.connected = true;
    await rerender(agent, vi.fn());

    // Trigger #3: returning to the foreground.
    await foreground();

    // Trigger #4: the attached turn ends.
    agent.state = { is_running: true };
    await rerender(agent, vi.fn());
    agent.state = { is_running: false };
    await rerender(agent, vi.fn());

    // All four fired inside one tick — the coalescer must collapse them.
    await act(async () => {
      vi.advanceTimersByTime(600);
    });
    expect(listRequests(agent), "four triggers inside 500ms → ONE request").toBe(1);
  });

  it("triggers_600ms_apart_produce_one_request_each", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    markLandOnChats(window.sessionStorage);
    const agent = makeAgent({ convo: "c1" });
    await renderHook(agent, vi.fn());

    await act(async () => {
      vi.advanceTimersByTime(600);
    });
    const afterFirst = listRequests(agent);
    expect(afterFirst, "the first trigger produced its request").toBeGreaterThanOrEqual(1);

    // A second, later trigger: 600ms apart → its own request.
    await foreground();
    await act(async () => {
      vi.advanceTimersByTime(600);
    });
    expect(listRequests(agent), "two triggers 600ms apart → TWO requests").toBe(afterFirst + 1);

    vi.useRealTimers();
  });
});

// ─── B2: the refused-resume fallback is LOCAL-only ────────────────────────

describe("useMobileChats — refused resume on a remote route", () => {
  it("remote_route_error_does_not_fall_back_or_notify", async () => {
    // The URL carries the route: this is a remote/cloud conversation.
    window.history.replaceState(null, "", "/?convo=c9&profile=home");
    const onNotice = vi.fn();
    const agent = makeAgent({ state: null, error: "remote down", convo: "c9" });
    await renderHook(agent, onNotice);

    expect(agent.switchConvo, "a remote refusal does NOT re-attach to a fresh chat").not.toHaveBeenCalled();
    expect(onNotice, "a remote refusal shows no refused-resume notice").not.toHaveBeenCalled();
  });

  it("local_route_error_still_falls_back_once", async () => {
    // LOCK: the existing one-shot local behaviour (P5) is preserved.
    const onNotice = vi.fn();
    const agent = makeAgent({ state: null, error: "load failed", convo: "c9" });
    await renderHook(agent, onNotice);

    expect(onNotice).toHaveBeenCalledWith("Couldn't reopen your last chat");
    expect(agent.switchConvo).toHaveBeenCalledTimes(1);
    expect(agent.switchConvo).toHaveBeenCalledWith(null, null);
  });
});

// ─── B3: a route error settles the list's loading ─────────────────────────

describe("useMobileChats — a route error settles loading", () => {
  it("a_failed_remote_route_does_not_leave_the_list_loading_forever", async () => {
    window.history.replaceState(null, "", "/?convo=c9&profile=home");
    markLandOnChats(window.sessionStorage);
    const agent = makeAgent({ state: null, error: "remote down", convo: "c9" });
    await renderHook(agent, vi.fn());

    expect(
      (api as { loaded: boolean } | null)?.loaded,
      "the route error settles the list loading (no indefinite spinner)",
    ).toBe(true);
  });
});