// @vitest-environment jsdom
//
// Contract C (copy) + D3 — what the noLocal cloud picker renders during an
// outage, and what the mobile shell may cover it with.
//
//   * Cloud CONNECTING renders reconnecting copy — never 'No machines yet'
//     (a connecting cloud has no devices yet, so rows are legitimately
//     empty; the empty copy would be a lie).
//   * Cloud ACTIVE + targets `unreachable: true` renders the unavailable
//     copy (the machines exist but none answered).
//   * Genuinely active + empty keeps the no-machines copy (LOCK).
//   * D3: a cloud-only boot with NO bound conversation must not cover the
//     picker with the mobile Chats overlay — even when the land-on-Chats
//     marker is set (the marker exists for the post-login restart; with
//     zero local profiles there is no conversation to leave yet).
//
// Harness: App.cloudPicker.test.tsx conventions (mocked useAgent,
// useCloudTargets, useCloud; raw DOM + act).

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import type { AgentConnection } from "./useAgent";
import { markLandOnChats, clearLandOnChats } from "./mobileStorage";

// ─── mocks (module-level mutable state, as App.cloudPicker does) ──────────

const mockSwitchConvo = vi.fn();
const mockState: AgentConnection = {
  connected: false,
  loadError: false,
  state: null,
  models: [],
  activeAlias: "",
  conversations: [],
  conversationsError: null,
  machines: [],
  commands: [],
  dirListing: null,
  recentDirs: [],
  noLocal: false,
  error: null,
  send: vi.fn(),
  convo: null,
  switchConvo: mockSwitchConvo,
  reconnect: () => {},
} satisfies AgentConnection;

vi.mock("./useAgent", () => ({
  useAgent: () => mockState,
}));
vi.mock("./uploads", () => ({ uploadFile: vi.fn() }));

const mockCloudTargets: {
  status: "loading" | "ready";
  rows: { name: string; origin: string; overrides_global: boolean; agents: [] }[];
  unreachable?: boolean;
} = { status: "ready", rows: [], unreachable: false };
vi.mock("./cloud/targets", () => ({
  useCloudTargets: () => mockCloudTargets,
  toCloudRows: () => [],
}));

const cloudBox = vi.hoisted(() => ({
  snapshot: null as { state: string } | null,
  devices: [] as unknown[],
}));
vi.mock("./cloud/useCloud", () => ({
  useCloud: () => ({
    snapshot: cloudBox.snapshot,
    available: true,
    stale: false,
    busy: false,
    error: null,
    error_code: null,
    dismissed: new Set<string>(),
  }),
  useCloudDevices: () => cloudBox.devices,
}));

import { App } from "./App";
import { COPY } from "./cloud/copy";
import { active, connecting } from "./cloud/testkit";

let root: Root | null = null;
let container: HTMLDivElement | null = null;

async function mountApp(): Promise<void> {
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
  await act(async () => {
    root!.render(<App />);
  });
}

const text = (): string => container?.textContent ?? "";

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({ ok: false, json: () => [] })));
});

beforeEach(() => {
  mockSwitchConvo.mockClear();
  mockState.noLocal = true; // every test in this file is a cloud-only boot
  mockState.convo = null;
  mockCloudTargets.status = "ready";
  mockCloudTargets.rows = [];
  mockCloudTargets.unreachable = false;
  cloudBox.snapshot = null;
  cloudBox.devices = [];
  clearLandOnChats(window.sessionStorage);
  delete (globalThis as { peakbotShell?: unknown }).peakbotShell;
  window.history.replaceState(null, "", "/");
});

afterEach(() => {
  act(() => {
    root?.unmount();
  });
  root = null;
  container?.remove();
  container = null;
  vi.unstubAllGlobals();
});

// ─── C: the picker copy during an outage ──────────────────────────────────

describe("App cloud picker — outage copy", () => {
  it("connecting_cloud_renders_reconnecting_copy_never_no_machines", async () => {
    cloudBox.snapshot = connecting();
    await mountApp();

    expect(
      text(),
      "a connecting cloud never claims 'No machines yet'",
    ).not.toContain(COPY.empty.noMachines);
    expect(
      text(),
      "the picker shows reconnecting copy",
    ).toMatch(/reconnect|connect/i);
  });

  it("active_but_unreachable_renders_unavailable_copy", async () => {
    cloudBox.snapshot = active([
      { id: "aa".repeat(32), name: "This phone", platform: "android", online: true, slug: "phone", self: true },
    ]);
    mockCloudTargets.unreachable = true;
    await mountApp();

    expect(text(), "unreachable is not the empty state").not.toContain(COPY.empty.noMachines);
    expect(text(), "the picker shows the unavailable copy").toMatch(/unavailable|reach/i);
  });

  it("genuinely_active_empty_keeps_the_no_machines_copy", async () => {
    // LOCK: the existing empty state is unchanged.
    cloudBox.snapshot = active([
      { id: "aa".repeat(32), name: "This phone", platform: "android", online: true, slug: "phone", self: true },
    ]);
    mockCloudTargets.unreachable = false;
    await mountApp();

    expect(text(), "the empty state keeps its copy").toContain(COPY.empty.noMachines);
  });
});

// ─── D3: the Chats overlay must not cover the cloud picker ────────────────

describe("App cloud-only boot — the mobile Chats overlay", () => {
  it("land_on_chats_marker_does_not_cover_the_picker_without_a_bound_convo", async () => {
    (globalThis as { peakbotShell?: unknown }).peakbotShell = "mobile";
    cloudBox.snapshot = active([]);
    markLandOnChats(window.sessionStorage);
    await mountApp();

    expect(
      container?.querySelector('[aria-label="Filter by profile"]'),
      "the Chats list overlay does not cover the cloud picker",
    ).toBeNull();
    expect(text(), "the picker itself is what the user sees").toContain(COPY.empty.noMachines);
  });
});