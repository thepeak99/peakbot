// T40 — cloud-only first run (cloud-first-run plan §7). When the server's
// `cloud_only` flag is true, the SPA mounts the cloud-first login screen
// (CloudFirst) instead of the chat App or the provider wizard. The chat
// (`App`) is not mounted directly, so `/ws` never 503s on an unconfigured
// cloud-only server. This applies regardless of `needs_setup` — both the
// initial no-config case and the post-restart case mount CloudFirst.

import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { act } from "react";
import type { ReactNode } from "react";
import { render } from "./cloud/testkit";
import { getSettings, getConfig } from "./settings/api";
import type { SettingsMeta } from "./settings/types";

// Mock the settings API to control the needs_setup/cloud_only flags.
vi.mock("./settings/api", () => ({
  getSettings: vi.fn(),
  getConfig: vi.fn(),
}));

// Mock the heavy components that Boot pulls in.
vi.mock("./settings/firstRun", () => ({
  FirstRun: () => <div data-testid="first-run">FirstRun</div>,
}));
vi.mock("./cloud/CloudFirst", () => ({
  CloudFirst: ({ children }: { children?: ReactNode }) => (
    <div data-testid="cloud-first">CloudFirst{children}</div>
  ),
}));

import { Boot } from "./Boot";

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

let container: HTMLDivElement | null = null;

afterEach(() => {
  const el = container;
  if (el) {
    act(() => el.remove());
  }
  container = null;
  vi.restoreAllMocks();
});

/** Build a settings meta with the given needs_setup/cloud_only. */
function settingsMeta(overrides: Partial<SettingsMeta>): SettingsMeta {
  return {
    needs_setup: true,
    cloud_only: false,
    legacy_layout: false,
    migrate_error: null,
    settings_available: true,
    global_path: "/tmp/config.yaml",
    repo_path: "/tmp/.peakbot/config.yaml",
    repo_exists: false,
    builtin_tools: [],
    tab_names: [],
    skills: [],
    builtin_persona: "You are PeakBot.",
    mcp_status: [],
    boot: { bind: "127.0.0.1:7823", token_source: "none", tls: false },
    facts: { os: "linux", arch: "x86_64", exe_path: "/tmp/pb", data_dir: "/tmp", version: "0.30.0", install: null },
    ...overrides,
  };
}

describe("Boot cloud_only", () => {
  // The real server shape for a cloud-only config is needs_setup:false +
  // cloud_only:true: the boot process writes the minimal cloud config and
  // re-loads, so `deps` is present (settings.rs derives `cloud_only` only
  // when deps.is_some() and the catalog has no home profile). This is the
  // exact combination that was previously unreachable because Boot returned
  // App whenever !needs_setup.
  it("mounts CloudFirst for the real post-restart server shape (needs_setup:false, cloud_only:true)", async () => {
    vi.mocked(getSettings).mockResolvedValue(settingsMeta({ needs_setup: false, cloud_only: true }));
    container = await render(
      <Boot><div data-testid="chat-app">Chat</div></Boot>
    );
    // CloudFirst is mounted (the mock passes children through; the real
    // CloudFirst holding the login pane is covered in CloudFirst.test.tsx).
    expect(container.querySelector("[data-testid='cloud-first']")).not.toBeNull();
  });

  it("mounts FirstRun when needs_setup and cloud_only is false (existing path unchanged)", async () => {
    vi.mocked(getSettings).mockResolvedValue(settingsMeta({ needs_setup: true, cloud_only: false }));
    vi.mocked(getConfig).mockResolvedValue({
      scope: "global",
      path: "/tmp/config.yaml",
      exists: true,
      text: "test",
      sha256: null,
    });
    container = await render(
      <Boot><div data-testid="chat-app">Chat</div></Boot>
    );
    // FirstRun renders the wizard.
    expect(container.querySelector("[data-testid='first-run']")).not.toBeNull();
  });

  it("mounts the chat app when needs_setup is false and cloud_only is false", async () => {
    vi.mocked(getSettings).mockResolvedValue(settingsMeta({ needs_setup: false, cloud_only: false }));
    container = await render(
      <Boot><div data-testid="chat-app">Chat</div></Boot>
    );
    expect(container.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });

  it("mounts the chat app when needs_setup is false and cloud_only is absent", async () => {
    vi.mocked(getSettings).mockResolvedValue(settingsMeta({ needs_setup: false }));
    container = await render(
      <Boot><div data-testid="chat-app">Chat</div></Boot>
    );
    expect(container.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });

  it("mounts the chat app when settings API errors", async () => {
    vi.mocked(getSettings).mockRejectedValue(new Error("API error"));
    container = await render(
      <Boot><div data-testid="chat-app">Chat</div></Boot>
    );
    // On settings API error, Boot falls back to the chat app (not blocked).
    expect(container.querySelector("[data-testid='chat-app']")).not.toBeNull();
  });
});
