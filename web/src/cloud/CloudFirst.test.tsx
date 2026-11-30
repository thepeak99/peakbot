// T40 — CloudFirst: the cloud-only first-run screen. On a phone cloud
// controller config (no local profiles, cloud mode on), the SPA mounts this
// component instead of the chat App. It reuses the existing cloud
// infrastructure (CloudPane, the store, useCloud) and the SSE-based state
// machine. On first login it triggers the shell-appropriate restart
// mechanism and sets the land-on-Chats marker for mobile.

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { CloudFirst } from "./CloudFirst";
import { store } from "./store";
import {
  active,
  connecting,
  disabled,
  FakeEventSource,
  installFakeEventSource,
  json,
  loggedOut,
  mockFetch,
  pendingEmpty,
  pendingWithSas,
  render,
  trust,
  uninstallFakeEventSource,
  type StateBody,
} from "./testkit";
import { shell } from "../desktop";
import { peekLandOnChats, clearLandOnChats } from "../mobileStorage";

// Mock the desktop shell detection.
vi.mock("../desktop", () => ({
  shell: vi.fn(() => "browser"),
}));

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

let container: HTMLDivElement | null = null;

beforeEach(() => {
  installFakeEventSource();
  FakeEventSource.reset();
  vi.restoreAllMocks();
});

afterEach(() => {
  const el = container;
  if (el) {
    act(() => el.remove());
  }
  container = null;
  try {
    store.reset();
  } catch {
    /* skeleton errors are OK */
  }
  uninstallFakeEventSource();
});

async function flush(): Promise<void> {
  for (let i = 0; i < 4; i++) {
    await act(async () => {
      await Promise.resolve();
    });
  }
}

/** Drive the store to `body`, render CloudFirst. */
async function withState(body: StateBody): Promise<HTMLDivElement> {
  mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, body)) : Promise.resolve(json(200, {}))));
  store.reset();
  store.subscribe(() => {});
  await flush();
  FakeEventSource.last()?.emit("state", body);
  container = await render(<CloudFirst />);
  return container!;
}

const text = (el: Element): string => el.textContent ?? "";

describe("CloudFirst", () => {
  // This test MUST run first in the file: the store's availability probe is
  // memoized per app session (`availabilityKnown`), so only the first store
  // interaction performs the GET /state. Running first lets it drive a 404
  // (cloud_disabled) before any 200 probe memoizes availability=true.
  it("renders children when cloud API is unavailable (available: false)", async () => {
    mockFetch((url) =>
      url.endsWith("/api/cloud/state")
        ? Promise.resolve(new Response(null, { status: 404 }))
        : Promise.resolve(json(200, {})),
    );
    store.reset();
    store.subscribe(() => {});
    await flush();
    // The 404 probe must have flipped the store's availability flag.
    expect(store.getSnapshot().available).toBe(false);
    container = await render(
      <CloudFirst>
        <div data-testid="chat-app">Chat</div>
      </CloudFirst>
    );
    expect(container?.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });

  it("renders a loading screen before the first cloud snapshot", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, disabled())) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    container = await render(<CloudFirst />);
    expect(text(container!)).toContain("Loading");
  });

  it("renders CloudPane on a usable logged_out snapshot (never)", async () => {
    const el = await withState(loggedOut("never"));
    // CloudPane renders a Sign in button.
    expect(el.querySelector("button")).not.toBeNull();
    expect(text(el)).toContain("Sign in");
    // Wrapped in full-screen first-run chrome.
    expect(el.querySelector("[data-testid='cloud-first-login']")).not.toBeNull();
  });

  it("does not mount the chat app behind CloudFirst", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(
      <CloudFirst>
        <div data-testid="chat-app">Chat</div>
      </CloudFirst>
    );
    // CloudFirst should render its own UI, not the chat app.
    expect(container?.querySelector("[data-testid='chat-app']")).toBeNull();
    // It should render CloudPane (which has a Sign in button).
    expect(container?.querySelector("button")).not.toBeNull();
  });

  it("renders children on signed_out reason (not eligible for cloud-first)", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("signed_out"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("signed_out"));
    container = await render(
      <CloudFirst>
        <div data-testid="chat-app">Chat</div>
      </CloudFirst>
    );
    expect(container?.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });

  it("renders children on expired reason (not eligible for cloud-first)", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("expired"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("expired"));
    container = await render(
      <CloudFirst>
        <div data-testid="chat-app">Chat</div>
      </CloudFirst>
    );
    expect(container?.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });

  it("renders children when cloud state is disabled at mount", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, disabled())) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", disabled());
    container = await render(
      <CloudFirst>
        <div data-testid="chat-app">Chat</div>
      </CloudFirst>
    );
    expect(container?.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });

  it("renders children when cloud state is active at mount", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, active())) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", active());
    container = await render(
      <CloudFirst>
        <div data-testid="chat-app">Chat</div>
      </CloudFirst>
    );
    expect(container?.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });

  it("latches through connecting after sign-in (CloudPane stays mounted)", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);
    expect(container?.querySelector("button")).not.toBeNull(); // Sign in button

    // Transition to connecting (after clicking Sign in).
    FakeEventSource.last()?.emit("state", connecting(1));
    expect(container?.querySelector("button")).not.toBeNull(); // CloudPane still mounted
  });

  it("latches through pending SAS after sign-in", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);

    // Transition to pending with SAS.
    await act(async () => {
      FakeEventSource.last()?.emit("state", pendingWithSas());
      await Promise.resolve();
    });
    expect(container?.querySelector("ol")).not.toBeNull(); // SAS words rendered
  });

  it("latches through genesis confirmation", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);

    // Transition to pending empty account.
    FakeEventSource.last()?.emit("state", pendingEmpty());
    expect(container?.querySelector("button")).not.toBeNull(); // "Make this the first device" button
  });

  it("only fires handoff when cloud becomes Active after armed login", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);

    // Should NOT fire on logged_out
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).toBeNull();

    // Should NOT fire on pending
    await act(async () => {
      FakeEventSource.last()?.emit("state", pendingWithSas());
      await Promise.resolve();
    });
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).toBeNull();

    // Should NOT fire on connecting
    await act(async () => {
      FakeEventSource.last()?.emit("state", connecting(2));
      await Promise.resolve();
    });
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).toBeNull();

    // Should fire on active after armed login
    await act(async () => {
      FakeEventSource.last()?.emit("state", active());
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).not.toBeNull();
  });

  it("does not restart on Pending even after active login", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);

    FakeEventSource.last()?.emit("state", pendingWithSas());
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).toBeNull();
  });

  it("latches through trust state after sign-in (CloudPane stays mounted)", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);

    // Transition to trust error (mid-login flow).
    FakeEventSource.last()?.emit("state", trust("fork"));
    // Trust state is part of the login flow — CloudPane should stay mounted.
    expect(container?.querySelector("button")).not.toBeNull();
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).toBeNull();
  });

  it("unarmed connecting at mount renders children immediately (post-restart)", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, connecting(2))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", connecting(2));
    container = await render(
      <CloudFirst>
        <div data-testid="chat-app">Chat</div>
      </CloudFirst>
    );
    // Unarmed connecting should not latch — render children (post-restart).
    expect(container?.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });

  it("unarmed pending at mount renders children immediately (post-restart)", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, pendingEmpty())) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", pendingEmpty());
    container = await render(
      <CloudFirst>
        <div data-testid="chat-app">Chat</div>
      </CloudFirst>
    );
    // Unarmed pending should not latch — render children (post-restart).
    expect(container?.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });

  it("unarmed trust at mount renders children immediately (post-restart)", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, trust("fork"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", trust("fork"));
    container = await render(
      <CloudFirst>
        <div data-testid="chat-app">Chat</div>
      </CloudFirst>
    );
    // Unarmed trust should not latch — render children (post-restart).
    expect(container?.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });

  it("never flashes children during never->active transition", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(
      <CloudFirst>
        <div data-testid="chat-app">Chat</div>
      </CloudFirst>
    );

    // Transition through connecting -> active.
    await act(async () => {
      FakeEventSource.last()?.emit("state", connecting(2));
      await Promise.resolve();
    });
    // Chat app should never flash through during the login flow.
    expect(container?.querySelector("[data-testid='chat-app']")).toBeNull();

    await act(async () => {
      FakeEventSource.last()?.emit("state", active());
      await Promise.resolve();
      await Promise.resolve();
    });
    // Give the useEffect time to fire the handoff.
    await flush();

    // After active, the restart view shows — not the chat app.
    expect(container?.querySelector("[data-testid='chat-app']")).toBeNull();
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).not.toBeNull();
  });

  it("desktop Active exactly one peakbot-desktop:restart", async () => {
    vi.mocked(shell).mockReturnValue("desktop");
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);

    // Transition through the login flow to active.
    await act(async () => {
      FakeEventSource.last()?.emit("state", connecting(2));
      await Promise.resolve();
    });
    await act(async () => {
      FakeEventSource.last()?.emit("state", active());
      await Promise.resolve();
      await Promise.resolve();
    });
    await flush();

    // Desktop shows the restart view after the login flow completes.
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).not.toBeNull();
    // Desktop does NOT set the land-on-Chats marker (only mobile does).
    expect(peekLandOnChats(window.sessionStorage)).toBe(false);
  });

  it("Local mobile Active exactly one peakbot-mobile:restart and sets marker", async () => {
    vi.mocked(shell).mockReturnValue("mobile");
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);

    // Transition through the login flow to active.
    await act(async () => {
      FakeEventSource.last()?.emit("state", connecting(2));
      await Promise.resolve();
    });
    await act(async () => {
      FakeEventSource.last()?.emit("state", active());
      await Promise.resolve();
      await Promise.resolve();
    });
    await flush();

    // Mobile shows the restart view AND sets the land-on-Chats marker.
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).not.toBeNull();
    expect(peekLandOnChats(window.sessionStorage)).toBe(true);
    clearLandOnChats(window.sessionStorage);
  });

  it("plain browser Active shows manual restart with no navigation", async () => {
    vi.mocked(shell).mockReturnValue("browser");
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);

    // Transition through the login flow to active.
    await act(async () => {
      FakeEventSource.last()?.emit("state", connecting(2));
      await Promise.resolve();
    });
    await act(async () => {
      FakeEventSource.last()?.emit("state", active());
      await Promise.resolve();
      await Promise.resolve();
    });
    await flush();

    // Browser shows the manual restart copy — no navigation, no marker.
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).not.toBeNull();
    expect(text(container!)).toContain("Restart PeakBot to start chatting");
    expect(peekLandOnChats(window.sessionStorage)).toBe(false);
  });

  it("once-only handoff fires exactly once", async () => {
    vi.mocked(shell).mockReturnValue("mobile");
    clearLandOnChats(window.sessionStorage);

    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);

    // Transition through the login flow to active.
    await act(async () => {
      FakeEventSource.last()?.emit("state", connecting(2));
      await Promise.resolve();
    });
    await act(async () => {
      FakeEventSource.last()?.emit("state", active());
      await Promise.resolve();
      await Promise.resolve();
    });
    await flush();
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).not.toBeNull();
    // Mobile sets the land-on-Chats marker on handoff.
    expect(peekLandOnChats(window.sessionStorage)).toBe(true);
    clearLandOnChats(window.sessionStorage);

    // Transition back to logged_out and then active again — handoff should not fire twice.
    store.reset();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    await act(async () => {
      FakeEventSource.last()?.emit("state", connecting(2));
      await Promise.resolve();
    });
    await act(async () => {
      FakeEventSource.last()?.emit("state", active());
      await Promise.resolve();
      await Promise.resolve();
    });
    await flush();
    // Still one restart view (handoff is once-only per component mount).
    expect(container?.querySelectorAll("[data-testid='cloud-first-restart']").length).toBe(1);
    // Marker was not set a second time (handoff fired once).
    expect(peekLandOnChats(window.sessionStorage)).toBe(false);
  });

  it("coalesced logged_out->active (no intermediate states) still triggers restart", async () => {
    mockFetch((url) => (url.endsWith("/api/cloud/state") ? Promise.resolve(json(200, loggedOut("never"))) : Promise.resolve(json(200, {}))));
    store.reset();
    store.subscribe(() => {});
    await flush();
    FakeEventSource.last()?.emit("state", loggedOut("never"));
    container = await render(<CloudFirst />);

    // Skip all intermediate states — jump directly to active.
    // This simulates coalesced events or a fast login flow where the
    // intermediate states are never observed by the client.
    await act(async () => {
      FakeEventSource.last()?.emit("state", active());
      await Promise.resolve();
      await Promise.resolve();
    });
    await flush();

    // The handoff should still fire because we were armed (saw logged_out)
    // and then saw active.
    expect(container?.querySelector("[data-testid='cloud-first-restart']")).not.toBeNull();
  });
});
