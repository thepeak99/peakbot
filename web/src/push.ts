// The SPA's only door to the native Android push surface. Available only
// inside the Android Tauri shell; every other environment (browser, desktop,
// iOS, missing IPC, bridge errors, malformed values) is unavailable (null).

import { shell } from "./desktop";
import { isAndroid } from "./platform";

export type PushPermission = "granted" | "denied" | "prompt";
export type PushStatus = { enabled: boolean; permission: PushPermission };

type Invoke = (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;

function available(): Invoke | null {
  if (shell() !== "mobile" || !isAndroid()) return null;
  const core = (globalThis as { __TAURI__?: { core?: { invoke?: Invoke } } }).__TAURI__?.core;
  if (!core?.invoke) return null;
  return core.invoke;
}

function sanitize(raw: unknown): PushStatus | null {
  if (raw === null || typeof raw !== "object" || Array.isArray(raw)) return null;
  const obj = raw as Record<string, unknown>;
  if (typeof obj.enabled !== "boolean") return null;
  const permission = obj.permission;
  if (permission !== "granted" && permission !== "denied" && permission !== "prompt") {
    return null;
  }
  return { enabled: obj.enabled, permission };
}

export async function getPushStatus(): Promise<PushStatus | null> {
  const invoke = available();
  if (!invoke) return null;
  try {
    return sanitize(await invoke("push_status"));
  } catch {
    return null;
  }
}

export async function setPushEnabled(enabled: boolean): Promise<PushStatus | null> {
  const invoke = available();
  if (!invoke) return null;
  try {
    return sanitize(await invoke("push_set_enabled", { enabled }));
  } catch {
    return null;
  }
}
