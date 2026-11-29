// P4 — the cloud-first first-run screen (design §7). When the server's
// `cloud_only` flag is true (a cloud-only config with no local profiles),
// the SPA mounts this component instead of the chat App, regardless of
// `needs_setup`. This covers both the initial no-config case and the
// post-restart case where the config has been written but the user hasn't
// logged in yet. It reuses the existing CloudPane and the SSE-based cloud
// state machine.
//
// The component is deliberately thin: the real cloud interaction lives in
// CloudPane and the store. This component orchestrates:
//   1. the loading screen before the first usable cloud snapshot,
//   2. mounting CloudPane once the state is usable (logged_out, reason
//      "never" — the device has never signed in),
//   3. latching through the login flow (connecting, pending, genesis, trust)
//      so CloudPane stays mounted,
//   4. firing the restart handoff exactly once when the state becomes Active
//      after an armed login,
//   5. the shell-appropriate restart: desktop → `peakbot-desktop:restart`,
//      Local mobile → land-on-Chats marker + `peakbot-mobile:restart`,
//      browser → honest manual-restart copy (no navigation).
//
// This component does NOT mount the chat app behind the login — that would
// cause /ws to 503 on an unconfigured cloud-only server. States that are not
// part of the first-login flow (signed_out, expired, active-at-mount, cloud
// API unavailable) render the children (the chat app) instead.

import { useEffect, useState } from "react";
import { CloudPane } from "./CloudPane";
import { useCloud } from "./useCloud";
import type { StateBody } from "./types";
import { markLandOnChats } from "../mobileStorage";
import { shell } from "../desktop";

/**
 * Is the cloud state "usable" for the first-login flow? Only logged_out with
 * reason "never" — the device has never signed in. signed_out / expired mean
 * the user previously signed in and then signed out or their token expired;
 * those go through the regular flow, not cloud-first onboarding.
 */
function isUsableCloudState(snapshot: StateBody | null): boolean {
  return (
    snapshot !== null &&
    snapshot.state === "logged_out" &&
    snapshot.reason === "never"
  );
}

/**
 * Is the cloud state part of the login flow we should latch through?
 * connecting, pending (all variants) and trust are all mid-login.
 */
function isInLoginFlow(snapshot: StateBody | null): boolean {
  if (snapshot === null) return false;
  switch (snapshot.state) {
    case "connecting":
    case "pending":
    case "trust":
      return true;
    default:
      return false;
  }
}


/**
 * Drive the shell-specific restart handoff. Desktop and Local mobile navigate
 * to their existing restart sentinels (the shell intercepts the navigation);
 * a plain browser has no automatic restart, so it performs no navigation.
 * Returns nothing — the restart view is rendered by the caller.
 */
function performHandoff(): void {
  const s = shell();
  if (s === "mobile") {
    // Set the land-on-Chats marker BEFORE navigating: the restarted core
    // must open on the Chats list. sessionStorage survives the in-process
    // core restart within the same webview session.
    markLandOnChats(window.sessionStorage);
    navigate("peakbot-mobile:restart");
  } else if (s === "desktop") {
    navigate("peakbot-desktop:restart");
  }
  // Browser: no navigation — the restart view shows manual copy.
}

function navigate(url: string): void {
  try {
    window.location.href = url;
  } catch {
    // jsdom / restricted environments: navigation is not implemented. The
    // restart view still renders; a real shell performs the navigation.
  }
}

/**
 * The "restart to start chatting" view shown after a successful first login.
 * Mirrors the existing first-run restart screen: desktop/mobile have already
 * navigated to their sentinel by the time this renders, so this is effectively
 * the browser's manual-restart copy.
 */
function RestartView() {
  return (
    <div
      data-testid="cloud-first-restart"
      className="flex h-dvh items-center justify-center bg-zinc-950 text-zinc-100"
    >
      <div className="w-full max-w-md rounded-xl border border-zinc-800 bg-zinc-900 p-6">
        <div className="space-y-3">
          <div className="text-lg font-semibold text-emerald-400">
            ✓ You're signed in
          </div>
          <p className="text-sm text-zinc-300">
            Your PeakBot device is connected.
          </p>
          <p className="text-sm text-zinc-300">
            Restart PeakBot to start chatting.
          </p>
          {/* Mobile shell: the shell restarts the in-process core; the anchor
              navigates `peakbot-mobile:restart`, which the nav guard classifies
              RestartLocal. */}
          {shell() === "mobile" && (
            <div>
              <a
                data-testid="cloud-first-restart-now"
                href="peakbot-mobile:restart"
                className="inline-block cursor-pointer rounded-md bg-emerald-700 px-4 py-1.5 text-sm font-medium text-white hover:bg-emerald-600"
              >
                Restart now
              </a>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}

export function CloudFirst({ children }: { children?: React.ReactNode }) {
  const { snapshot, available } = useCloud();
  const [handoffFired, setHandoffFired] = useState(false);
  // "armed" tracks whether we saw the initial logged_out state that triggers
  // the first-login flow. Once armed, any transition to active means the
  // login succeeded.
  const [armed, setArmed] = useState(false);

  // Arm when we see the initial logged_out state (the first-login entry point).
  useEffect(() => {
    if (!armed && isUsableCloudState(snapshot)) {
      setArmed(true);
    }
  }, [armed, snapshot]);

  // Fire the handoff exactly once per page life, when the state becomes
  // Active after arming. The setState + navigation are side effects,
  // so they belong in an effect; the predicate is evaluated synchronously.
  const shouldFireHandoff = !handoffFired && armed && snapshot?.state === "active";
  useEffect(() => {
    if (!shouldFireHandoff) return;
    setHandoffFired(true);
    performHandoff();
  }, [shouldFireHandoff]);

  // Cloud API unavailable (cloud_disabled / network) → the regular flow.
  if (!available) {
    return <>{children}</>;
  }

  // Active at mount, before arming → the user is already signed in.
  if (snapshot?.state === "active" && !armed) {
    return <>{children}</>;
  }

  // Unarmed login-flow states (post-restart connecting/pending/trust) →
  // render children immediately; they're not part of a first-login flow.
  if (!armed && isInLoginFlow(snapshot)) {
    return <>{children}</>;
  }

  // Any state outside the first-login flow → the regular flow. An armed
  // Active state is excluded here so it can fall through to the handoff view.
  if (
    snapshot !== null &&
    !isUsableCloudState(snapshot) &&
    !isInLoginFlow(snapshot) &&
    snapshot.state !== "active"
  ) {
    return <>{children}</>;
  }

  // No snapshot yet → loading (never flash the children on an eligible boot).
  if (snapshot === null) {
    return (
      <div
        data-testid="cloud-first-loading"
        className="flex h-dvh items-center justify-center bg-zinc-950 text-sm text-zinc-500"
      >
        Loading…
      </div>
    );
  }

  // Armed login completed → the restart handoff view.
  if (handoffFired) {
    return <RestartView />;
  }

  // The login pane wrapped in full-screen first-run chrome consistent
  // with the restart view — CloudPane itself is a compact Settings-sized
  // pane; the chrome gives it the proper standalone onboarding context.
  return (
    <div
      data-testid="cloud-first-login"
      className="flex h-dvh items-center justify-center bg-zinc-950 text-zinc-100"
    >
      <div className="w-full max-w-md rounded-xl border border-zinc-800 bg-zinc-900 p-6">
        <CloudPane />
      </div>
    </div>
  );
}
