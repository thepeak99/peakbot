// T40 — mobile useMobileChats honors the land-on-Chats marker. After a
// successful cloud-first login and restart, the marker tells the mobile shell
// to open the Chats list instead of the last opened conversation.

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { useMobileChats } from "./useMobileChats";
import {
  markLandOnChats,
  clearLandOnChats,
  peekLandOnChats,
} from "./mobileStorage";
import type { AgentConnection } from "./useAgent";
import type { ConversationSummary } from "./state";

// Stub agent connection for the hook.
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

let api: unknown;
let container: HTMLDivElement | null = null;
let root: Root | null = null;

function Harness({ agent, onNotice }: { agent: StubAgent; onNotice: (m: string) => void }) {
  api = useMobileChats(agent as unknown as AgentConnection, onNotice);
  return null;
}

async function renderHook(agent: StubAgent, onNotice: (m: string) => void): Promise<void> {
  await act(async () => {
    root?.unmount();
  });
  root = null;
  container?.remove();
  container = document.createElement("div");
  document.body.appendChild(container);
  await act(async () => {
    root = createRoot(container!);
    root.render(<Harness agent={agent} onNotice={onNotice} />);
  });
}

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  // Force mobile shell detection.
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

describe("useMobileChats landOnChats", () => {
  it("shows chats screen when landOnChats marker is set", async () => {
    markLandOnChats(window.sessionStorage);
    const agent = makeAgent();
    await renderHook(agent, vi.fn());
    expect(api).not.toBeNull();
    expect((api as { screen: string }).screen).toBe("chats");
  });

  it("clears the marker after reading it", async () => {
    markLandOnChats(window.sessionStorage);
    expect(peekLandOnChats(window.sessionStorage)).toBe(true);

    const agent = makeAgent();
    await renderHook(agent, vi.fn());
    expect((api as { screen: string }).screen).toBe("chats");

    expect(peekLandOnChats(window.sessionStorage)).toBe(false);
  });

  it("shows conversation screen when marker is not set", async () => {
    const agent = makeAgent();
    await renderHook(agent, vi.fn());
    expect((api as { screen: string }).screen).toBe("conversation");
  });
});
