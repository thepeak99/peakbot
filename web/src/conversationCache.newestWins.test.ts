// @vitest-environment node
//
// C5 — cache write shape (locked design):
//   • Per-entry put + retention in ONE transaction — no clear/re-put, so
//     concurrent writes to DIFFERENT keys all survive.
//   • Per-key `createNewestWins` coalescing: one write in flight; a pending
//     newest replaces the older pending; EVERY caller still resolves.
//
// Compile-RED until `./conversationCache` exports `createNewestWins`.
// (Entry cap 20 / total 24 MiB / oversize 8 MiB eviction itself is already
// pinned by conversationCache.test.ts "content bounds" — consolidated there.)

import { beforeEach, describe, expect, it } from "vitest";
import { indexedDB as fakeIndexedDB } from "fake-indexeddb";
import { createConversationCache, createNewestWins } from "./conversationCache";

beforeEach(() => {
  Object.defineProperty(globalThis, "indexedDB", {
    value: fakeIndexedDB,
    writable: true,
    configurable: true,
  });
});

/** Let queued microtasks/timers run. */
const tick = (): Promise<void> => new Promise((r) => setTimeout(r, 0));

describe("createNewestWins per-key coalescing", () => {
  it("deferred A,B,C runs A then C — the pending newest replaces B — and resolves every caller", async () => {
    const gates: Array<() => void> = [];
    const runs: string[] = [];
    const wins = createNewestWins((value: string) => {
      runs.push(value);
      return new Promise<void>((resolve) => {
        gates.push(() => resolve());
      });
    });

    const pA = wins("A");
    const pB = wins("B");
    const pC = wins("C");
    await tick();

    // Only ONE write is in flight while A has not finished.
    expect(runs).toEqual(["A"]);

    gates[0]!(); // A's write completes -> the pending NEWEST (C) runs next.
    await tick();
    expect(runs).toEqual(["A", "C"]);

    gates[1]!(); // C completes.
    await Promise.all([pA, pB, pC]); // EVERY caller resolves — none hangs.

    // B was superseded while pending: it never reached the write fn.
    expect(runs).toEqual(["A", "C"]);
  });

  it("resolves immediately when no write is in flight", async () => {
    const runs: number[] = [];
    const wins = createNewestWins(async (value: number) => {
      runs.push(value);
    });
    await wins(1);
    await wins(2);
    expect(runs).toEqual([1, 2]);
  });

  it("a rejected write does not wedge the key: a later enqueue still runs", async () => {
    let failNext = true;
    const runs: string[] = [];
    const wins = createNewestWins((value: string) => {
      runs.push(value);
      return failNext
        ? Promise.reject(new Error("quota"))
        : Promise.resolve();
    });
    await expect(wins("x")).rejects.toThrow("quota");
    failNext = false;
    await wins("y");
    expect(runs).toEqual(["x", "y"]);
  });
});

describe("saveOpenedContent write shape", () => {
  it("overlapping same-key saves: the newest wins", async () => {
    const cache = await createConversationCache();
    await cache.saveOpenedContent("r", "k", null, { v: 1 }, { now: 1 });
    await cache.saveOpenedContent("r", "k", null, { v: 2 }, { now: 2 });
    const hit = await cache.getOpenedContent("r", "k");
    expect(hit).not.toBeNull();
    expect((hit!.state as { v: number }).v).toBe(2);
    await cache.close();
  });

  it("concurrent saves to DIFFERENT keys all survive (per-entry put, no clear/re-put)", async () => {
    const cache = await createConversationCache();
    await Promise.all([
      cache.saveOpenedContent("r", "a", null, { k: "a" }, { now: 1 }),
      cache.saveOpenedContent("r", "b", null, { k: "b" }, { now: 2 }),
      cache.saveOpenedContent("r", "c", null, { k: "c" }, { now: 3 }),
    ]);
    // A clear/re-put race drops earlier entries; per-entry puts keep all.
    expect(await cache.getOpenedContent("r", "a")).not.toBeNull();
    expect(await cache.getOpenedContent("r", "b")).not.toBeNull();
    expect(await cache.getOpenedContent("r", "c")).not.toBeNull();
    await cache.close();
  });

  it("an oversize skip has no side effects on existing entries", async () => {
    const cache = await createConversationCache({ maxEntryBytes: 200 });
    await cache.saveOpenedContent("r", "small", null, { chat: ["ok"] }, { now: 1 });
    await cache.saveOpenedContent("r", "huge", null, { chat: ["x".repeat(1000)] }, { now: 2 });

    expect(await cache.getOpenedContent("r", "huge")).toBeNull();
    const small = await cache.getOpenedContent("r", "small");
    expect(small).not.toBeNull();
    expect((small!.state as { chat: string[] }).chat).toEqual(["ok"]);
    await cache.close();
  });

  it("retention evicts ONLY the oldest entry past the cap (the 21st keeps 20)", async () => {
    const cache = await createConversationCache({ maxEntries: 20 });
    for (let i = 0; i < 21; i++) {
      await cache.saveOpenedContent("r", `k${i}`, null, { i }, { now: 1000 + i });
    }
    expect(await cache.getOpenedContent("r", "k0")).toBeNull(); // oldest evicted
    expect(await cache.getOpenedContent("r", "k1")).not.toBeNull();
    expect(await cache.getOpenedContent("r", "k20")).not.toBeNull(); // newest kept
    await cache.close();
  });
});