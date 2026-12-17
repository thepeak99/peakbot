// RED contract tests — web/src/push.ts (Android push slice 3, web half).
//
// push.ts is the SPA's ONLY door to the native push surface. It exists
// only inside the ANDROID Tauri shell and speaks exactly the two app
// commands the mobile capabilities grant — `push_status` and
// `push_set_enabled` (pass-A contract + mobile/src-tauri capabilities).
// Everything else is `unavailable` (null): browser, desktop shell, iOS
// (no APNs in this slice), missing IPC, bridge rejections, malformed
// native values.
//
// EXPECTED RED: web/src/push.ts does not exist yet — the import below
// fails and every test fails for the right reason.
//
// Expected surface (the contract these tests compile against):
//   export type PushPermission = "granted" | "denied" | "prompt";
//   export type PushStatus = { enabled: boolean; permission: PushPermission };
//   export function getPushStatus(): Promise<PushStatus | null>;
//   export function setPushEnabled(enabled: boolean): Promise<PushStatus | null>;
//
// Rules under test:
//   - outside Android Tauri => null, ZERO invoke calls (the shell check is
//     desktop.ts's marker + platform.ts's UA — never `window.isTauri`).
//   - the Android shell invokes `push_status` with NO args and
//     `push_set_enabled` with EXACTLY {enabled} — one-arg invoke form for
//     the payload-less command (desktop.ts's convention), no extra keys
//     (no token ever rides out).
//   - only the SANITIZED status is returned: a native object carrying
//     token/cloud/bearer keys is reduced to {enabled, permission} —
//     those secrets never cross the bridge into JS state.
//   - bridge rejections and malformed native values map to null
//     (unavailable), never a throw and never a partial status.
//
// Harness: the globals are stubbed the way desktop.test.ts /
// UpdateBanner.test.tsx do it (peakbotShell marker + __TAURI__.core.invoke
// + a navigator.userAgent spy for the Android check). Each test calls
// installShell exactly once. Runs under the `node` environment like the
// rest of the pure-logic web tests.

import { afterEach, describe, expect, it, vi } from "vitest";
import { getPushStatus, setPushEnabled } from "./push";

const ANDROID_UA =
  "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/126.0.0.0 Mobile Safari/537.36; wv";
const IPHONE_UA =
  "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";

type TauriGlobal = {
  peakbotShell?: unknown;
  __TAURI__?: { core?: { invoke?: unknown } };
};
const g = globalThis as TauriGlobal;

let invoke: ReturnType<typeof vi.fn>;

interface ShellOpts {
  /** The shell marker: "mobile" (the Android app), "desktop", or absent (browser). */
  shell?: "mobile" | "desktop";
  /** Navigator UA. Default: the Android WebView UA. */
  ua?: string;
  /** Install __TAURI__ IPC. Default: true. */
  ipc?: boolean;
  /** What the invoke mock returns per command. A function receives the
   *  command name + args (use it for rejections). Default: a plain
   *  {enabled: false, permission: "granted"} status for both commands. */
  results?: Record<string, unknown>;
}

function installShell(opts: ShellOpts = {}): void {
  if (opts.shell) g.peakbotShell = opts.shell;
  const uaSpy = vi.spyOn(navigator, "userAgent", "get");
  uaSpy.mockReturnValue(opts.ua ?? ANDROID_UA);
  if (opts.ipc !== false) {
    const results = opts.results ?? {};
    invoke = vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
      const r = results[cmd];
      if (typeof r === "function") {
        return (r as (c: string, a?: unknown) => unknown)(cmd, args);
      }
      if (r !== undefined) return r;
      return { enabled: false, permission: "granted" };
    });
    g.__TAURI__ = { core: { invoke } };
  }
}

afterEach(() => {
  vi.restoreAllMocks();
  delete g.__TAURI__;
  delete g.peakbotShell;
});

// ── availability: only inside the Android Tauri shell ────────────────────

describe("push.ts — availability", () => {
  it("is unavailable in a browser (no shell marker) even with an Android UA", async () => {
    installShell({ ua: ANDROID_UA });
    await expect(getPushStatus()).resolves.toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("is unavailable on the desktop shell", async () => {
    installShell({ shell: "desktop" });
    await expect(getPushStatus()).resolves.toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("is unavailable on iOS (mobile shell, iPhone UA) — no APNs in this slice", async () => {
    installShell({ shell: "mobile", ua: IPHONE_UA });
    await expect(getPushStatus()).resolves.toBeNull();
    await expect(setPushEnabled(true)).resolves.toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("is unavailable without the Tauri IPC", async () => {
    installShell({ shell: "mobile", ipc: false });
    await expect(getPushStatus()).resolves.toBeNull();
    await expect(setPushEnabled(true)).resolves.toBeNull();
  });
});

// ── the two app commands, exact names + args ─────────────────────────────

describe("push.ts — the two app commands", () => {
  it("invokes push_status with no args and resolves the native status", async () => {
    installShell({
      shell: "mobile",
      results: { push_status: { enabled: true, permission: "granted" } },
    });
    await expect(getPushStatus()).resolves.toEqual({
      enabled: true,
      permission: "granted",
    });
    expect(invoke).toHaveBeenCalledTimes(1);
    // One-arg invoke form — push_status takes no payload.
    expect(invoke).toHaveBeenCalledWith("push_status");
  });

  it("setPushEnabled(true) invokes push_set_enabled with exactly {enabled:true}", async () => {
    installShell({
      shell: "mobile",
      results: { push_set_enabled: { enabled: true, permission: "granted" } },
    });
    await expect(setPushEnabled(true)).resolves.toEqual({
      enabled: true,
      permission: "granted",
    });
    // Deep equality pins the args object: no extra keys (no token), and
    // the exact command name.
    expect(invoke).toHaveBeenCalledWith("push_set_enabled", { enabled: true });
  });

  it("setPushEnabled(false) invokes push_set_enabled with exactly {enabled:false}", async () => {
    installShell({
      shell: "mobile",
      results: { push_set_enabled: { enabled: false, permission: "granted" } },
    });
    await expect(setPushEnabled(false)).resolves.toEqual({
      enabled: false,
      permission: "granted",
    });
    expect(invoke).toHaveBeenCalledWith("push_set_enabled", { enabled: false });
  });
});

// ── sanitization + error mapping ──────────────────────────────────────────

describe("push.ts — sanitization and error mapping", () => {
  it("returns only the sanitized status — token/cloud/bearer never cross", async () => {
    installShell({
      shell: "mobile",
      results: {
        push_status: {
          enabled: true,
          permission: "granted",
          token: "fcm-secret-token",
          cloud: { state: "active" },
          bearer: "session-secret",
        },
      },
    });
    const status = await getPushStatus();
    // toEqual is strict about extra keys: any leak fails here.
    expect(status).toEqual({ enabled: true, permission: "granted" });
  });

  it("maps a bridge rejection to unavailable (null), never a throw", async () => {
    installShell({
      shell: "mobile",
      results: {
        push_status: () => Promise.reject(new Error("ipc boom")),
        push_set_enabled: () => Promise.reject(new Error("ipc boom")),
      },
    });
    await expect(getPushStatus()).resolves.toBeNull();
    await expect(setPushEnabled(true)).resolves.toBeNull();
  });

  it("maps a non-object native value to unavailable", async () => {
    installShell({ shell: "mobile", results: { push_status: "nope" } });
    await expect(getPushStatus()).resolves.toBeNull();
  });

  it("maps a fieldless native object to unavailable", async () => {
    installShell({ shell: "mobile", results: { push_status: {} } });
    await expect(getPushStatus()).resolves.toBeNull();
  });

  it("maps wrong-typed fields to unavailable", async () => {
    installShell({
      shell: "mobile",
      results: { push_status: { enabled: "yes", permission: "granted" } },
    });
    await expect(getPushStatus()).resolves.toBeNull();
  });

  it("maps an unknown permission value to unavailable", async () => {
    installShell({
      shell: "mobile",
      results: { push_status: { enabled: true, permission: "weird" } },
    });
    await expect(getPushStatus()).resolves.toBeNull();
  });

  it("maps a missing permission to unavailable", async () => {
    installShell({ shell: "mobile", results: { push_status: { enabled: true } } });
    await expect(getPushStatus()).resolves.toBeNull();
  });

  it("passes the three permission values through verbatim", async () => {
    const values = ["granted", "denied", "prompt"] as const;
    let i = 0;
    installShell({
      shell: "mobile",
      results: {
        push_status: () => {
          const permission = values[i % values.length];
          i += 1;
          return { enabled: false, permission };
        },
      },
    });
    for (const permission of values) {
      await expect(getPushStatus()).resolves.toEqual({ enabled: false, permission });
    }
  });
});
