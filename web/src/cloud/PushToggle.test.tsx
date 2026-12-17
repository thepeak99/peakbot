// RED contract tests — web/src/cloud/PushToggle.tsx (the mobile Cloud
// settings pane's push control, Android push slice 3).
//
// EXPECTED RED: web/src/cloud/PushToggle.tsx does not exist yet — the
// import below fails and every test fails for the right reason.
//
// Locked behaviour:
//   - hidden when push is unavailable (browser / desktop shell / iOS /
//     no IPC — the push.ts availability rules, tested there): renders
//     NOTHING, zero invoke calls.
//   - shows the CURRENT enabled state: a role="switch" control whose
//     aria-checked mirrors the native status (exactly one interactive
//     element — no exact-convo controls, no new settings page chrome).
//   - toggling calls setPushEnabled: enabling invokes
//     `push_set_enabled` with exactly {enabled:true} (no token key).
//   - enabling with DENIED permission stays off and shows a concise
//     permission notice.
//   - toggling off flips immediately — the UI never waits on the cloud
//     round-trip (the cloud-error half of this is pinned Rust-side by
//     tests/cloud_push_sync_tests.rs: the error is logged, the toggle
//     is Kotlin's).
//   - NO FCM token text in the DOM: even when the native status carries
//     a token, push.ts sanitizes it away before the component sees it.
//
// Harness modeled on UpdateBanner.test.tsx: createRoot/act from
// react(-dom)/client, raw DOM queries (this repo has no
// testing-library), globals stubbed at the __TAURI__/UA/marker level so
// the REAL push.ts runs behind the component (no module mocks).
// jsdom via vitest.config.ts's src/cloud/**/*.test.tsx glob.

import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { PushToggle } from "./PushToggle";

const ANDROID_UA =
  "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/126.0.0.0 Mobile Safari/537.36; wv";
const IPHONE_UA =
  "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";

type TauriGlobal = {
  peakbotShell?: unknown;
  __TAURI__?: { core?: { invoke?: unknown } };
};
const g = globalThis as TauriGlobal;

// React 19's flushSync checks IS_REACT_ACT_ENVIRONMENT (same as
// UpdateBanner.test.tsx).
beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean })
    .IS_REACT_ACT_ENVIRONMENT = true;
});

let container: HTMLDivElement | null = null;
let root: Root | null = null;
let invoke: ReturnType<typeof vi.fn>;

interface MountOpts {
  /** The shell marker; absent => browser. */
  shell?: "mobile" | "desktop";
  /** Navigator UA. Default: the Android WebView UA. */
  ua?: string;
  /** Install __TAURI__ IPC. Default: true. */
  ipc?: boolean;
  /** The push_status responder. Default: {enabled:false, granted}. */
  status?: () => Promise<unknown> | unknown;
  /** The push_set_enabled responder. Default: echoes the requested
   *  enabled value back with a granted permission. */
  setEnabled?: (enabled: boolean) => Promise<unknown> | unknown;
}

async function mountToggle(opts: MountOpts = {}): Promise<HTMLDivElement> {
  if (opts.shell) g.peakbotShell = opts.shell;
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(opts.ua ?? ANDROID_UA);
  invoke = vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    if (cmd === "push_status") {
      return opts.status
        ? opts.status()
        : { enabled: false, permission: "granted" };
    }
    if (cmd === "push_set_enabled") {
      const enabled = args?.enabled === true;
      return opts.setEnabled
        ? opts.setEnabled(enabled)
        : { enabled, permission: "granted" };
    }
    return undefined;
  });
  // The IPC stub is installed even for the non-mobile cases: those tests
  // must fail on the SHELL/UA gate, not on a missing __TAURI__.
  if (opts.ipc !== false) g.__TAURI__ = { core: { invoke } };

  container = document.createElement("div");
  document.body.appendChild(container);
  await act(async () => {
    root = createRoot(container!);
    root.render(<PushToggle />);
  });
  return container;
}

afterEach(() => {
  act(() => {
    root?.unmount();
  });
  root = null;
  container?.remove();
  container = null;
  vi.restoreAllMocks();
  delete g.__TAURI__;
  delete g.peakbotShell;
});

const sw = (el: HTMLElement): HTMLElement | null =>
  el.querySelector('[role="switch"]');

const clicks = (el: HTMLElement): number =>
  el.querySelectorAll("button, [role='switch'], input, a").length;

async function clickSwitch(el: HTMLElement): Promise<void> {
  const s = sw(el);
  expect(s, "the switch is rendered before the click").not.toBeNull();
  await act(async () => {
    s!.click();
  });
}

// ── hidden when unavailable ───────────────────────────────────────────────

describe("PushToggle — visibility", () => {
  it("renders nothing in a browser even with an Android UA", async () => {
    const el = await mountToggle({});
    expect(el.textContent).toBe("");
    expect(sw(el)).toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("renders nothing on the desktop shell", async () => {
    const el = await mountToggle({ shell: "desktop" });
    expect(el.textContent).toBe("");
    expect(invoke).not.toHaveBeenCalled();
  });

  it("renders nothing on iOS (no APNs in this slice)", async () => {
    const el = await mountToggle({ shell: "mobile", ua: IPHONE_UA });
    expect(el.textContent).toBe("");
    expect(invoke).not.toHaveBeenCalled();
  });

  it("renders nothing without the Tauri IPC", async () => {
    const el = await mountToggle({ shell: "mobile", ipc: false });
    expect(el.textContent).toBe("");
    expect(invoke).not.toHaveBeenCalled();
  });
});

// ── the current enabled state ─────────────────────────────────────────────

describe("PushToggle — status display", () => {
  it("shows the switch OFF for a disabled native status", async () => {
    const el = await mountToggle({
      shell: "mobile",
      status: () => ({ enabled: false, permission: "granted" }),
    });
    const s = sw(el);
    expect(s).not.toBeNull();
    expect(s!.getAttribute("aria-checked")).toBe("false");
  });

  it("shows the switch ON for an enabled native status", async () => {
    const el = await mountToggle({
      shell: "mobile",
      status: () => ({ enabled: true, permission: "granted" }),
    });
    expect(sw(el)!.getAttribute("aria-checked")).toBe("true");
  });

  it("renders exactly one control — no extra settings-page chrome", async () => {
    const el = await mountToggle({
      shell: "mobile",
      status: () => ({ enabled: false, permission: "granted" }),
    });
    expect(clicks(el)).toBe(1);
  });
});

// ── toggling ──────────────────────────────────────────────────────────────

describe("PushToggle — toggling", () => {
  it("toggling on invokes push_set_enabled with exactly {enabled:true}", async () => {
    const el = await mountToggle({ shell: "mobile" });
    await clickSwitch(el);
    expect(invoke).toHaveBeenCalledWith("push_set_enabled", { enabled: true });
    expect(sw(el)!.getAttribute("aria-checked")).toBe("true");
  });

  it("toggling off invokes push_set_enabled with exactly {enabled:false} and flips immediately", async () => {
    const el = await mountToggle({
      shell: "mobile",
      status: () => ({ enabled: true, permission: "granted" }),
    });
    await clickSwitch(el);
    expect(invoke).toHaveBeenCalledWith("push_set_enabled", { enabled: false });
    // The UI flips from the native answer — it never waits on the cloud
    // round-trip (the cloud-error half is pinned Rust-side by
    // push_sync_cloud_error_not_retried_or_cached).
    expect(sw(el)!.getAttribute("aria-checked")).toBe("false");
  });

  it("enabling with DENIED permission stays off and shows a permission notice", async () => {
    const el = await mountToggle({
      shell: "mobile",
      setEnabled: () => ({ enabled: false, permission: "denied" }),
    });
    await clickSwitch(el);
    expect(sw(el)!.getAttribute("aria-checked")).toBe("false");
    expect(el.textContent).toMatch(/permission/i);
  });
});

// ── the token never crosses ───────────────────────────────────────────────

describe("PushToggle — no FCM token", () => {
  it("keeps the token out of the DOM and out of the toggle args", async () => {
    const el = await mountToggle({
      shell: "mobile",
      status: () => ({
        enabled: false,
        permission: "granted",
        token: "fcm-secret-xyz",
      }),
    });
    expect(el.textContent).not.toContain("fcm-secret-xyz");
    await clickSwitch(el);
    // Deep equality: the args object carries the enabled flag and nothing
    // else — no token key rides out through the toggle.
    expect(invoke).toHaveBeenCalledWith("push_set_enabled", { enabled: true });
  });
});
