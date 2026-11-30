// T40 — land-on-Chats marker (cloud-first-run plan §8). After a successful
// first login, the SPA writes a sessionStorage marker so that on the next
// boot it opens the Chats list instead of the last opened conversation.

import { describe, expect, it } from "vitest";
import {
  markLandOnChats,
  peekLandOnChats,
  clearLandOnChats,
} from "./mobileStorage";

describe("land-on-Chats marker", () => {
  it("mark then peek returns true", () => {
    markLandOnChats(window.sessionStorage);
    expect(peekLandOnChats(window.sessionStorage)).toBe(true);
  });

  it("peek returns false when not marked", () => {
    clearLandOnChats(window.sessionStorage);
    expect(peekLandOnChats(window.sessionStorage)).toBe(false);
  });

  it("clear removes the marker", () => {
    markLandOnChats(window.sessionStorage);
    expect(peekLandOnChats(window.sessionStorage)).toBe(true);
    clearLandOnChats(window.sessionStorage);
    expect(peekLandOnChats(window.sessionStorage)).toBe(false);
  });

  it("peek is idempotent (does not clear)", () => {
    markLandOnChats(window.sessionStorage);
    expect(peekLandOnChats(window.sessionStorage)).toBe(true);
    expect(peekLandOnChats(window.sessionStorage)).toBe(true);
  });

  it("graceful when sessionStorage throws", () => {
    const throwing = {
      getItem: () => { throw new Error("denied"); },
      setItem: () => { throw new Error("denied"); },
      removeItem: () => { throw new Error("denied"); },
    } as unknown as Storage;
    expect(() => markLandOnChats(throwing)).not.toThrow();
    expect(() => peekLandOnChats(throwing)).not.toThrow();
    expect(() => clearLandOnChats(throwing)).not.toThrow();
  });

  it("once-only: clear after read", () => {
    // The land-on-Chats marker is designed to be consumed once.
    markLandOnChats(window.sessionStorage);
    expect(peekLandOnChats(window.sessionStorage)).toBe(true);
    // After consuming (reading), clear it so it's a one-shot marker.
    clearLandOnChats(window.sessionStorage);
    expect(peekLandOnChats(window.sessionStorage)).toBe(false);
  });
});
