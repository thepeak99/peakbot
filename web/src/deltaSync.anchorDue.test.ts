// @vitest-environment node
//
// C1 — the moving-anchor decision is a PURE function of the locked design:
//   anchorDue(announced, next, applied, every, fullFrame) -> boolean
// Compile-RED until `./deltaSync` exports `anchorDue` (no production stub).
//
// Table (design summary):
//   next null                     -> false (nothing to announce)
//   identical n + epoch           -> false (no reannounce of an unchanged base)
//   same n, new epoch             -> true  (lineage moved: re-anchor)
//   full frame                    -> true  even with < `every` rows
//   suffix applied >= every       -> true  (cadence)
//   suffix applied <  every       -> false (below cadence)

import { describe, expect, it } from "vitest";
import { anchorDue } from "./deltaSync";
import type { Anchor } from "./state";

const base: Anchor = { n: 12, timestamp: "t12", epoch: 5 };

describe("anchorDue (pure moving-anchor decision)", () => {
  it("is false when there is no next cursor — even for a full frame", () => {
    expect(anchorDue(base, null, 10, 10, false)).toBe(false);
    expect(anchorDue(null, null, 25, 10, true)).toBe(false);
  });

  it("is false for an identical announced cursor: no reannounce of an unchanged base", () => {
    // Same n AND same epoch — including the full-frame case: a duplicate
    // full frame must not reannounce the base it already announced.
    expect(anchorDue(base, { n: 12, timestamp: "t12", epoch: 5 }, 0, 10, false)).toBe(false);
    expect(anchorDue(base, { n: 12, timestamp: "t12", epoch: 5 }, 0, 10, true)).toBe(false);
  });

  it("is true for the same n on a NEW epoch: the lineage moved, re-anchor", () => {
    expect(anchorDue(base, { n: 12, timestamp: "t12", epoch: 6 }, 0, 10, false)).toBe(true);
  });

  it("is true for a full frame even with fewer than `every` rows", () => {
    // A full frame re-anchors regardless of cadence: the client now holds a
    // complete base it can prove, so it may offer it to the server at once.
    expect(anchorDue(null, { n: 3, timestamp: "t3", epoch: 1 }, 3, 10, true)).toBe(true);
    expect(anchorDue(base, { n: 2, timestamp: "t2", epoch: 5 }, 2, 10, true)).toBe(true);
  });

  it("is true once >= `every` rows were applied on a suffix (cadence)", () => {
    expect(anchorDue(null, { n: 20, timestamp: "t20", epoch: 5 }, 10, 10, false)).toBe(true);
    expect(anchorDue(base, { n: 32, timestamp: "t32", epoch: 5 }, 20, 10, false)).toBe(true);
  });

  it("is false below the cadence on a suffix frame", () => {
    expect(anchorDue(base, { n: 15, timestamp: "t15", epoch: 5 }, 3, 10, false)).toBe(false);
    expect(anchorDue(null, { n: 4, timestamp: "t4", epoch: 1 }, 4, 10, false)).toBe(false);
  });

  it("honours an injectable cadence", () => {
    expect(anchorDue(null, { n: 2, timestamp: "t2", epoch: 1 }, 2, 3, false)).toBe(false);
    expect(anchorDue(null, { n: 3, timestamp: "t3", epoch: 1 }, 3, 3, false)).toBe(true);
  });
});