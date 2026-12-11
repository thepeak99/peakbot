// @vitest-environment jsdom
//
// C3 (pure half) — route resolution (locked design):
//   resolveProfileRoute(profile, catalog, selection):
//     • a KNOWN route is retained, never overwritten by the selection;
//     • a NULL route adopts `selection.profile` ONLY when the catalog marks
//       that profile `origin: "remote"`;
//     • local/global selections stay null — they are intentionally not cached.
//   profileFromUrl() normalises the empty `?profile=` to null.
//
// Compile-RED until `./state` exports `resolveProfileRoute`.

import { afterEach, describe, expect, it } from "vitest";
import { profileFromUrl, resolveProfileRoute } from "./state";
import type { CatalogProfile, Selection } from "./types";

const catalog: CatalogProfile[] = [
  {
    name: "remote-one",
    origin: "remote",
    overridesGlobal: false,
    agents: [],
    machine: "https://r.example.com",
  },
  { name: "home", origin: "global", overridesGlobal: false, agents: [], machine: null },
  { name: "repo-p", origin: "repo", overridesGlobal: false, agents: [], machine: null },
];

const sel = (profile: string): Selection => ({
  profile,
  agent: "a",
  subagentModels: {},
});

afterEach(() => {
  window.history.replaceState(null, "", "/");
});

describe("resolveProfileRoute", () => {
  it("retains a known route — even against a different selection", () => {
    expect(resolveProfileRoute("remote-one", catalog, sel("home"))).toBe("remote-one");
    expect(resolveProfileRoute("home", catalog, sel("remote-one"))).toBe("home");
  });

  it("retains a route the catalogue no longer knows (known = non-null)", () => {
    expect(resolveProfileRoute("gone", catalog, sel("remote-one"))).toBe("gone");
  });

  it("adopts a remote selection when the route is null", () => {
    expect(resolveProfileRoute(null, catalog, sel("remote-one"))).toBe("remote-one");
  });

  it("leaves local/global selections null (intentionally not cached)", () => {
    expect(resolveProfileRoute(null, catalog, sel("home"))).toBeNull();
    expect(resolveProfileRoute(null, catalog, sel("repo-p"))).toBeNull();
  });

  it("stays null for an absent or unknown selection", () => {
    expect(resolveProfileRoute(null, catalog, undefined)).toBeNull();
    expect(resolveProfileRoute(null, catalog, null)).toBeNull();
    expect(resolveProfileRoute(null, catalog, sel("not-in-catalog"))).toBeNull();
  });
});

describe("profileFromUrl normalises empty to null", () => {
  it("?profile= reads as absent (null), not the empty string", () => {
    window.history.replaceState(null, "", "/?profile=");
    expect(profileFromUrl()).toBeNull();
  });

  it("?profile=name reads as the name", () => {
    window.history.replaceState(null, "", "/?profile=remote-one");
    expect(profileFromUrl()).toBe("remote-one");
  });

  it("absent param reads as null", () => {
    window.history.replaceState(null, "", "/");
    expect(profileFromUrl()).toBeNull();
  });
});