// ChatList — the offline single-machine status (contract D1/D2).
//
// With ONE machine selected that is known offline, the Chats screen must
// show exactly ONE inline offline/error status offering Retry — not the
// offline empty state AND the red error banner stacked on top of each
// other (the outage storm's duplicate copy). With the All-machines filter
// the existing error banner is retained (LOCK).
//
// Harness: ChatList.machines.test.tsx conventions (raw DOM, localStorage
// machine filter, §2.7 testids).

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { ChatList } from "./ChatList";
import { MACHINE_KEY } from "../mobileStorage";
import type { ConversationSummary, WireMachineStatus } from "../state";
import type { CatalogProfile } from "../types";

const LOCAL = "dev";
const WB = "https://10.0.0.5:7823";

const CATALOG: CatalogProfile[] = [
  { name: LOCAL, origin: "global", overridesGlobal: false, machine: null, agents: [], color: "teal" },
  { name: "work", origin: "remote", overridesGlobal: false, machine: WB, agents: [], color: "blue" },
];

const STATUS_WB_DOWN: WireMachineStatus[] = [{ id: WB, online: false }];

const row = (id: string, profile: string | null): ConversationSummary =>
  ({
    id,
    name: `convo ${id}`,
    updated_at: "2026-11-10T12:00:00.000Z",
    message_count: 3,
    model: "sonnet",
    active: false,
    profile,
  }) as ConversationSummary;

const CONVOS: ConversationSummary[] = [row("c-local-1", LOCAL), row("c-wb", "work")];

// ChatList gains an `onRetry` prop with this feature; cast it on so the
// test compiles against today's interface and fails on BEHAVIOUR.
type ListProps = React.ComponentProps<typeof ChatList> & { onRetry?: () => void };

interface HarnessProps {
  over: Partial<ListProps>;
  onRetry: ReturnType<typeof vi.fn>;
}

let container: HTMLDivElement | null = null;
let root: Root | null = null;

function Harness({ over, onRetry }: HarnessProps) {
  const props: ListProps = {
    conversations: CONVOS,
    catalog: CATALOG,
    loaded: true,
    unread: new Set<string>(),
    connected: false,
    error: null,
    onOpen: () => {},
    onNew: () => {},
    machineStatus: STATUS_WB_DOWN,
    onRetry,
    ...over,
  };
  return <ChatList {...(props as React.ComponentProps<typeof ChatList>)} />;
}

async function render(over: Partial<ListProps> = {}, onRetry = vi.fn()): Promise<HTMLElement> {
  if (container === null) {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container!);
  }
  await act(async () => {
    root!.render(<Harness over={over} onRetry={onRetry} />);
  });
  return container!;
}

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  window.localStorage.clear();
  window.history.replaceState(null, "", "/");
});

afterEach(() => {
  act(() => {
    root?.unmount();
  });
  root = null;
  container?.remove();
  container = null;
  window.localStorage.clear();
  vi.restoreAllMocks();
});

const retryButton = (el: HTMLElement): HTMLElement | null =>
  Array.from(el.querySelectorAll<HTMLElement>("button")).find((b) =>
    /retry|try again/i.test(b.textContent ?? ""),
  ) ?? null;

const errorBanner = (el: HTMLElement): HTMLElement | null =>
  el.querySelector<HTMLElement>('[data-testid="chats-error"]');

// ─── D1: single selected known-offline machine ────────────────────────────

describe("ChatList — one offline machine selected", () => {
  it("shows one inline offline status with Retry and no duplicate error banner", async () => {
    window.localStorage.setItem(MACHINE_KEY, JSON.stringify({ v: 1, kind: "one", id: WB }));
    const el = await render({ error: "remote down", connected: false });

    // The inline offline status exists (existing M8 behaviour — LOCK).
    const empty = el.querySelector<HTMLElement>('[data-testid="chat-empty"]');
    expect(empty, "the offline empty state renders").not.toBeNull();
    expect(empty!.textContent).toContain("is offline");

    // ONE status: the red duplicate banner is suppressed for the single
    // machine view — the offline status IS the error display.
    expect(
      errorBanner(el),
      "no duplicate error banner while one offline machine is selected",
    ).toBeNull();

    // And it offers Retry.
    expect(retryButton(el), "the offline status offers Retry").not.toBeNull();
  });

  it("retry invokes onRetry exactly once", async () => {
    window.localStorage.setItem(MACHINE_KEY, JSON.stringify({ v: 1, kind: "one", id: WB }));
    const onRetry = vi.fn();
    const el = await render({ error: "remote down", connected: false }, onRetry);

    const btn = retryButton(el);
    expect(btn, "Retry renders").not.toBeNull();
    await act(async () => {
      btn!.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
    });
    expect(onRetry, "one click → exactly one reconnect").toHaveBeenCalledTimes(1);
  });
});

// ─── D1 (LOCK): All machines retains the existing banner ──────────────────

describe("ChatList — All machines filter during an outage", () => {
  it("keeps the existing error banner", async () => {
    const el = await render({ error: "remote down", connected: false });
    expect(errorBanner(el), "All machines keeps the banner").not.toBeNull();
    expect(errorBanner(el)!.textContent).toBe("remote down");
  });
});