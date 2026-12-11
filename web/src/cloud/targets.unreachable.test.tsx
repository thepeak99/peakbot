// Contract C (targets) — cloud targets settle instead of spinning forever.
//
//   * When EVERY eligible peer profile fetch fails, the status leaves
//     `loading` and becomes `ready` with `rows: []` and `unreachable: true`
//     (the outage currently pins the picker on the loading spinner for good:
//     `commit()` runs only on success).
//   * A later success (e.g. the visibilitychange retry) adds rows WITHOUT
//     re-entering `loading`.
//
// Harness: targets.test.tsx conventions (mocked useCloudDevices + testkit
// mockFetch/render).

import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { useCloudTargets } from "./targets";
import { device, mockFetch, json } from "./testkit";
import { render, unmount } from "./testkit";

// Per-test device list through a hoisted mutable holder.
const devicesBox = vi.hoisted(() => ({ list: [] as unknown[] }));
vi.mock("./useCloud", () => ({
  useCloudDevices: () => devicesBox.list,
}));

// Statuses observed across renders — the "never re-enters loading" check.
let seen: string[] = [];

function Inspector() {
  const targets = useCloudTargets();
  seen.push(targets.status);
  const unreachable =
    (targets as { unreachable?: boolean }).unreachable === true;
  const rows = targets.status === "ready" ? targets.rows : [];
  return (
    <div>
      <span data-testid="status">{targets.status}</span>
      <span data-testid="unreachable">{String(unreachable)}</span>
      <span data-testid="rows">{JSON.stringify(rows)}</span>
    </div>
  );
}

const status = (el: HTMLElement): string =>
  el.querySelector<HTMLElement>('[data-testid="status"]')!.textContent!;
const unreachable = (el: HTMLElement): boolean =>
  el.querySelector<HTMLElement>('[data-testid="unreachable"]')!.textContent === "true";
const rows = (el: HTMLElement): unknown[] =>
  JSON.parse(el.querySelector<HTMLElement>('[data-testid="rows"]')!.textContent!);

/** Let the pending fetch promises settle inside `act`. */
async function settle(): Promise<void> {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
}

beforeAll(() => {
  (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

let container: HTMLDivElement | null = null;

afterEach(async () => {
  seen = [];
  if (container) await unmount(container);
  container = null;
  devicesBox.list = [];
  vi.restoreAllMocks();
});

describe("useCloudTargets — every peer failed (the outage)", () => {
  it("all_peer_failures_settle_ready_empty_unreachable", async () => {
    mockFetch(async (url) => {
      if (url.includes("/profiles")) throw new Error("network error");
      return json(200, {});
    });
    devicesBox.list = [device({ id: "d1", slug: "desk" })];

    container = await render(<Inspector />);
    await settle();

    expect(status(container), "the loading spinner settles").toBe("ready");
    expect(rows(container), "no rows while unreachable").toEqual([]);
    expect(unreachable(container), "the picker is marked unreachable").toBe(true);
  });

  it("later_success_adds_rows_without_re_entering_loading", async () => {
    let calls = 0;
    mockFetch(async (url) => {
      if (!url.includes("/profiles")) return json(200, {});
      calls += 1;
      if (calls === 1) throw new Error("network error"); // the outage
      return json(200, { profiles: [{ name: "home" }] }); // the recovery
    });
    devicesBox.list = [device({ id: "d1", slug: "desk" })];

    container = await render(<Inspector />);
    await settle();
    expect(status(container), "settles during the outage").toBe("ready");
    expect(unreachable(container), "marked unreachable during the outage").toBe(true);

    // The app's foreground retry: immediate refetch of the failed peer.
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => "visible",
    });
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await settle();

    expect(status(container), "the recovery stays ready").toBe("ready");
    expect(rows(container), "the recovered rows appear").toEqual([
      expect.objectContaining({ name: "home@desk" }),
    ]);
    expect(
      seen.filter((s) => s === "loading"),
      "loading is entered exactly once — the success never re-enters it",
    ).toHaveLength(1);
  });

  it("a_partial_failure_keeps_ready_rows_and_is_not_unreachable", async () => {
    // LOCK: only an EVERY-peer failure marks unreachable.
    mockFetch(async (url) => {
      if (url.includes("/d1/profiles")) throw new Error("network error");
      return json(200, { profiles: [{ name: "home" }] });
    });
    devicesBox.list = [device({ id: "d1", slug: "desk" }), device({ id: "d2", slug: "work" })];

    container = await render(<Inspector />);
    await settle();

    expect(status(container), "a successful peer settles the picker").toBe("ready");
    expect(rows(container)).toEqual([expect.objectContaining({ name: "home@work" })]);
    expect(unreachable(container), "a partial failure is not unreachable").toBe(false);
  });
});