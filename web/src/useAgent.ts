// WebSocket client hook. Connects to `GET /ws`, parses protocol frames
// (state.ts `OutboundMessage`), and exposes the latest `AppState`, the
// model list, connection status, and a `send` for inbound messages.
//
// Sticky sessions (issue #118): the conversation id rides in the URL
// (`?convo=…`). On connect the client sends `attach {convo}`; the server
// binds to (or resumes / mints) that session and replies `attached {convo}`.
// A reconnect re-sends the same id, so a dropped socket rejoins the *same*
// live session instead of starting a fresh transcript. The URL is kept in
// sync with the session's current conversation so refresh/bookmark/share all
// land on the same session.
//
// Liveness: the server beats a `heartbeat` frame every 20 s. Once a socket
// has produced one, a watchdog (liveness.ts) restarts it after > 45 s of
// silence; resume signals (tab visible, bfcache restore, network back,
// mobile `peakbot-resume`) restart it at once when it is not provably
// healthy. A server that never beats never arms the watchdog.
//
// Connection health: `connected` is the ATTACH, not the open — a remote can
// accept a socket and still fail it. The retry ladder grows per failed
// cycle (open/error/close without `attached`); only an attach that survives
// `HEALTHY_DWELL_MS` resets it, so a flapping remote never storms.

import { useCallback, useEffect, useRef, useState } from "react";
import { WATCHDOG_TICK_MS, heard, shouldReconnect } from "./liveness";
import { createLastSeen } from "./lastSeen";
import { profileFromUrl, resolveProfileRoute, setConvoInUrl } from "./state";
import {
  ANCHOR_EVERY,
  anchorDue,
  anchorFor,
  mergeSuffix,
  syncAnchorFrame,
} from "./deltaSync";
import { getSharedConversationCache, type ConversationCache, type CacheRow } from "./conversationCache";
import { mergeListing, quiesceAppStateForCache, shouldCacheState } from "./conversationMerge";
import { store as cloudStore } from "./cloud/store";
import { diag, errorFields } from "./diag";
import type {
  Anchor,
  AppState,
  ConversationSummary,
  DirListing,
  InboundMessage,
  ModelInfo,
  SlashCommand,
  WireMachineStatus,
} from "./state";

export interface AgentConnection {
  /** True iff the CURRENT socket received `attached` and has not closed —
   * an open handshake alone is NOT connected (a failing remote accepts,
   * answers an error, and closes without ever attaching). */
  connected: boolean;
  /** True only while the bound (non-null) convo has NO live content yet and
   * the load failed: an error frame or an unintentional socket close. Cleared
   * by the first live state frame for the binding or by a rebind/switch.
   * The UI shows the ONE generic copy for it — `LOAD_ERROR_COPY`. */
  loadError: boolean;
  /** Always describes `convo` (or is null). Live once this socket's first
   *  `state` frame lands; before that, right after a binding move, it is the
   *  conversation's last-seen snapshot with in-flight-turn fields quiesced
   *  (lastSeen.ts), or null if none is held. A reconnect of the same
   *  conversation keeps the live snapshot. */
  state: AppState | null;
  models: ModelInfo[];
  activeAlias: string;
  conversations: ConversationSummary[];
  conversationsError: string | null;
  /** Machine statuses of the last `conversations_list` frame (remote
   * servers only); `[]` when the frame omitted them (old/no-remote server).
   * A fresh frame replaces the previous snapshot. */
  machines: WireMachineStatus[];
  commands: SlashCommand[];
  /** Latest `dir_listing` reply for the cwd picker (request/response over the
   * socket, not part of AppState — browsing is ephemeral). `null` until the
   * first `list_dir` is answered. */
  dirListing: DirListing | null;
  /** Most-recently-used directories for the cwd picker's "Recent" section
   * (newest-first, deduped, existing dirs only, cwd excluded, max 8). Empty
   * until the first `request_recent_dirs` is answered. */
  recentDirs: string[];
  /** Set after receiving the `no_local_profile` frame: the local config has
   * no profiles to attach to. The SPA shows the cloud picker instead of
   * reconnecting. */
  noLocal: boolean;
  error: string | null;
  send: (msg: InboundMessage) => void;
  /** The conversation this socket is bound to: seeded from the URL, then
   * following the server's `attached` / `state` (which `/new`, `/model` and
   * `/load` move under us). `null` until a fresh session is bound. */
  convo: string | null;
  /** Switch this client to another conversation by re-attaching: bind the new
   * id and reconnect the socket. Shares the live session if one is active,
   * else resumes it from disk — the same handshake as first load, so no
   * `/load` (which would clear background processes). `null` starts a new
   * conversation (the server mints the session and replies `attached`).
   * `profile` (re-)binds the socket to a catalogue profile — remote profiles
   * route through the relay; `null` means local. `agent` rides the ONE
   * attach of the fresh socket, so the new conversation starts on that pair.
   * `firstFrame` is held and sent exactly once on the attach that succeeds —
   * the busy-session seam (a session verb can't ride the live socket); a
   * later switchConvo overwrites it, so it never reaches a different
   * conversation. A tagged wire frame (callers pass fresh literals, so the
   * `type` tag is the contract, not the `InboundMessage` union). */
  switchConvo: (
    id: string | null,
    profile?: string | null,
    agent?: string,
    firstFrame?: { type: string; [key: string]: unknown },
  ) => void;
  /** Force ONE immediate reconnect now, superseding any pending backoff
   * retry and resetting the ladder to its base delay. */
  reconnect: () => void;
}

function wsUrl(): string {
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  return `${proto}//${window.location.host}/ws`;
}

/** The ONE user-visible copy for a failed conversation load (C8): generic —
 * route, cursor and the server's raw message live in the diagnostics logs. */
export const LOAD_ERROR_COPY = "Couldn't load this conversation";

/** Best-effort cache, bounded: a blocked/hung IndexedDB must never stop the
 * socket from attaching (the server then sends a full frame). */
const CACHE_BOOT_TIMEOUT_MS = 250;

/** The `?convo=` id from the address bar, or `null` if absent. The URL is the
 * *only* binding: a new window with no `?convo=` starts a fresh conversation;
 * a refresh, reopened same-URL tab, or shared link rejoins the same session. */
function convoFromUrl(): string | null {
  return new URLSearchParams(window.location.search).get("convo");
}

/** Reconnect ladder: the first delay doubles per failed cycle up to the cap.
 * Only a healthy attach or an explicit restart resets it — never an open. */
const BASE_RECONNECT_MS = 500;
const MAX_RECONNECT_MS = 8000;
/** An attach that stays open this long counts as HEALTHY: it resets the
 * ladder and clears the error. An attach dying sooner keeps the ladder
 * growing — a flapping remote must not reset on every cycle. */
const HEALTHY_DWELL_MS = 2000;

/** The stable cache origin for a profile route: direct remote → the origin
 * URL, cloud → `cloud://<DeviceID>` (never the renameable slug). The list
 * rows' `machine` is the primary source; this is the cold-boot fallback that
 * reads the state frame's catalog (and the cloud device roster). */
function stableOriginForRoute(
  route: string,
  catalog: readonly { name: string; machine?: string | null }[] | undefined,
): string {
  const machine = catalog?.find((p) => p.name === route)?.machine ?? null;
  if (!machine) return route;
  if (machine.includes("://")) return machine; // direct remote origin
  // A bare value is a cloud device slug: resolve it to the stable DeviceID.
  const snapshot = cloudStore.getSnapshot().snapshot;
  if (snapshot && snapshot.state === "active") {
    const device = snapshot.devices.find((d) => d.slug === machine);
    if (device) return `cloud://${device.id}`;
  }
  return route; // unknown slug ⇒ keep the route (never a bare slug key)
}

export function useAgent(): AgentConnection {
  const [connected, setConnected] = useState(false);
  const [state, setState] = useState<AppState | null>(null);
  // Synchronous mirror so a socket frame/attach never reads a stale render.
  const stateRef = useRef<AppState | null>(null);
  // Generic load-error boolean (C8): the ref is the logic source (frame
  // handlers read it synchronously), the state drives the visible banner.
  const [loadError, setLoadErrorState] = useState(false);
  const loadErrorRef = useRef(false);
  const setLoadError = useCallback((value: boolean): void => {
    if (loadErrorRef.current === value) return;
    loadErrorRef.current = value;
    setLoadErrorState(value);
  }, []);
  // Per-socket delta state. `announcedRef` is the last cursor this client
  // gave the server (attach `since`, or a `sync_anchor` sent after an
  // applied frame): the cadence baseline AND the duplicate-announcement
  // guard (n + epoch — a duplicate full frame never reannounces an
  // unchanged base). A base we cannot prove forces a full re-attach.
  const announcedRef = useRef<Anchor | null>(null);
  const forceFullRef = useRef(false);
  // The bounded cold-cache wait; cleared on unmount so no timer survives.
  const bootTimerRef = useRef<number | undefined>(undefined);
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [activeAlias, setActiveAlias] = useState("");
  const [conversations, setConversations] = useState<ConversationSummary[]>([]);
  const [conversationsError, setConversationsError] = useState<string | null>(
    null,
  );
  const [machines, setMachines] = useState<WireMachineStatus[]>([]);
  const [commands, setCommands] = useState<SlashCommand[]>([]);
  const [dirListing, setDirListing] = useState<DirListing | null>(null);
  const [recentDirs, setRecentDirs] = useState<string[]>([]);
  const [noLocal, setNoLocal] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // One per hook instance (lazy): the last-seen cache behind the invariant
  // "`state` always describes `convo`" (design §3).
  const [lastSeen] = useState(createLastSeen);
  // Conversation cache: shared per-origin list snapshots + opened content.
  const cacheRef = useRef<ConversationCache | null>(null);
  // Stable origin per profile route, learned from list rows: direct remote →
  // origin URL, cloud → `cloud://<DeviceID>`. Drives content-cache origin.
  const machineByProfileRef = useRef(new Map<string, string>());
  useEffect(() => {
    let cancelled = false;
    void getSharedConversationCache().then(async (c) => {
      if (cancelled) return;
      cacheRef.current = c;
      // Paint cached list snapshots before any live frame arrives (the list
      // is refreshed on open anyway). A live response replaces this.
      const origins = await c.listOrigins();
      const cachedByOrigin: Record<string, CacheRow[]> = {};
      for (const origin of origins) {
        const rows = await c.getOriginList(origin);
        if (rows) cachedByOrigin[origin] = rows;
      }
      if (!cancelled && Object.keys(cachedByOrigin).length > 0) {
        const cached = mergeListing({
          live: [],
          cachedByOrigin,
          replacedOrigins: [],
          limit: 100,
        });
        setConversations((prev) => (prev.length > 0 ? prev : cached));
      }
    });
    return () => {
      cancelled = true;
    };
  }, []);

  const wsRef = useRef<WebSocket | null>(null);
  const restartRef = useRef<() => void>(() => {});
  const backoffRef = useRef(BASE_RECONNECT_MS); // ms, capped at MAX_RECONNECT_MS
  // The healthy-dwell timer armed by `attached`: only an attach that SURVIVES
  // HEALTHY_DWELL_MS resets the ladder + clears the error. Guarded by socket
  // identity so a replaced socket's timer can never mutate its state.
  const dwellTimerRef = useRef<number | undefined>(undefined);
  // Per-socket liveness clock (liveness.ts): null until this socket's first
  // `heartbeat`, so a server that never beats never trips the watchdog.
  const lastHeardRef = useRef<number | null>(null);
  // The conversation this client is bound to. Seeded from the URL (the only
  // binding), updated by `attached`/state, re-sent verbatim on reconnect.
  const convoRef = useRef<string | null>(convoFromUrl());
  // The profile this socket attaches under (the routing key, design §6.4).
  // Seeded from the URL, re-sent verbatim on EVERY reconnect — a retry is
  // also remote (G7). `null` = local; the key is omitted from the frame.
  // A null route is ADOPTED from a live state frame whose selection the
  // catalogue marks remote (see the state-frame handler); a known route is
  // never overwritten.
  const profileRef = useRef<string | null>(profileFromUrl());
  // Checkpoint bookkeeping (cache cadence): rows counted against the last
  // saved snapshot, keyed by convo so it never leaks across rebinds or
  // server-side conversation moves.
  const savedRowsRef = useRef<{ convo: string | null; rows: number }>({
    convo: null,
    rows: 0,
  });
  // Rides exactly one attach (a switchConvo with an agent), then clears, so
  // reconnects re-send only (convo, profile).
  const attachAgentRef = useRef<string | null>(null);
  // A session verb held for the fresh conversation's first attach. Sent once
  // on the `attached` that succeeds; survives a reconnect before then.
  const pendingFrameRef = useRef<{ type: string; [key: string]: unknown } | null>(null);
  // A control frame (stop/pause/resume) sent while the socket is not OPEN is
  // held here; flushed exactly once after the next successful `attached`. The
  // verb slot (`pendingFrameRef`) and the control slot have different lifetimes:
  // a verb can never ride into a conversation the user did not ask for, but a
  // control (stop/pause/resume) must reach the conversation it was intended for.
  const pendingControlRef = useRef<{ type: string; [key: string]: unknown } | null>(null);
  const [convo, setConvo] = useState<string | null>(convoRef.current);
  // Pending reconnect timer; shared so `switchConvo` can cancel it.
  const reconnectTimerRef = useRef<number | undefined>(undefined);
  // True once a live `state` frame for the current binding has landed; the
  // cached-content replay must never overwrite it.
  const liveArrivedRef = useRef(false);
  // Generation token, bumped on each rebind so a slow cache read from a
  // previous binding can be discarded.
  const replayTokenRef = useRef(0);
  // The ONE cache-load seam (C7): the current binding's opened-content read,
  // deduped by (route, convo, token) so a reconnect re-awaits the same load
  // instead of starting a second one. A rebind moves to a new key; the old
  // load's paint is discarded by the token guard below.
  const cachedLoadRef = useRef<{ key: string; promise: Promise<void> } | null>(null);

  /** Load the bound conversation's persistent snapshot and paint it quiesced.
   * Called from `onopen` (the ONE call site — cold boot and switch/rebind
   * attaches both funnel through it) and bounded there by
   * `CACHE_BOOT_TIMEOUT_MS`: a slow read degrades to a full attach, never a
   * held socket and never a visible error. The paint guards (token, convo,
   * live frame) mean a late read can never overwrite live content or another
   * binding. Read failures log full detail — best-effort, never thrown. */
  const loadCachedBinding = useCallback((): Promise<void> => {
    const id = convoRef.current;
    const route = profileRef.current;
    if (id === null || route === null) return Promise.resolve(); // local never cached
    const token = replayTokenRef.current;
    const key = `${route}\u0000${id}\u0000${token}`;
    const existing = cachedLoadRef.current;
    if (existing !== null && existing.key === key) return existing.promise;
    const promise = (async () => {
      let cache = cacheRef.current;
      try {
        if (cache === null) cache = await getSharedConversationCache();
        cacheRef.current = cache;
        const hit = await cache.getOpenedContent(route, id);
        const cachedId = (hit?.state as { conversation?: { id?: string } } | undefined)
          ?.conversation?.id;
        if (!hit) {
          diag("debug", "cache.miss", { convo: id, route });
        } else if (cachedId !== id) {
          diag("debug", "cache.stale_discard", { convo: id, route });
        } else if (
          token === replayTokenRef.current &&
          convoRef.current === id &&
          !liveArrivedRef.current
        ) {
          diag("debug", "cache.hit", { convo: id, route });
          const cached = quiesceAppStateForCache(hit.state) as unknown as AppState;
          stateRef.current = cached;
          setState(cached);
        } else {
          // A live frame or a rebind superseded this read while it was in
          // flight — the cache loses, by design.
          diag("debug", "cache.stale_discard", { convo: id, route });
        }
      } catch (err) {
        // Best-effort cache: a failure is a full attach, never a broken socket.
        diag("warn", "cache.read_failed", { ...errorFields(err), convo: id, route });
      }
    })();
    cachedLoadRef.current = { key, promise };
    return promise;
  }, []);

  // Single place that moves the binding: ref (for reconnects), state (for
  // consumers) and the URL (refresh / bookmark / share). `profile` is only
  // written when given — server echoes move the convo, never the profile.
  const bindConvo = useCallback((id: string | null, profile?: string | null) => {
    convoRef.current = id;
    if (profile !== undefined) profileRef.current = profile;
    setConvo(id);
    setConvoInUrl(id, profileRef.current);
  }, []);

  // Move the binding to a conversation this socket has no live frame for:
  // swap `state` to its last-seen snapshot (or null) so it can never
  // describe the previous conversation (design §4.1).
  const rebind = useCallback((id: string | null, profile?: string | null) => {
    bindConvo(id, profile);
    const recalled = lastSeen.recall(profileRef.current, id);
    stateRef.current = recalled;
    setState(recalled);
    // The previous socket's error / model alias / generic load error are not
    // this convo's. The opened-content read for the new binding is NOT
    // started here: the fresh socket's `onopen` funnels every binding
    // (cold boot included) through the one bounded `loadCachedBinding`.
    setError(null);
    setActiveAlias("");
    setLoadError(false);
    liveArrivedRef.current = false;
    announcedRef.current = null;
    forceFullRef.current = false;
    savedRowsRef.current = { convo: null, rows: 0 };
    // Bump the generation so a slow cache read from the PREVIOUS binding is
    // discarded by `loadCachedBinding`'s token guard.
    ++replayTokenRef.current;
  }, [bindConvo, lastSeen, setLoadError]);

  // History entries keep the URL they were created with, so a back-traversal
  // can show a conversation we no longer are bound to — re-sync to the binding.
  useEffect(() => {
    const onPopstate = () => setConvoInUrl(convoRef.current, profileRef.current);
    window.addEventListener("popstate", onPopstate);
    return () => window.removeEventListener("popstate", onPopstate);
  }, []);

  const send = useCallback((msg: InboundMessage) => {
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(msg));
      // A control sent immediately while OPEN supersedes any older held control
      // (e.g. stop clicked during reconnect, pause clicked after socket
      // reopened). Clearing here prevents the older held frame from flushing
      // later and overriding the newer immediate one.
      if (msg.type === "stop" || msg.type === "pause" || msg.type === "resume") {
        pendingControlRef.current = null;
      }
    } else {
      // Socket not open: only control frames are held; all other frames
      // (prompts, slash commands, etc.) are dropped.
      if (msg.type === "stop" || msg.type === "pause" || msg.type === "resume") {
        pendingControlRef.current = msg;
      }
    }
  }, []);

  // Slash-command list is a global constant — fetch it once, not per WS
  // connection. On failure the palette is simply empty (a typed command
  // still dispatches server-side).
  useEffect(() => {
    let cancelled = false;
    fetch("/commands")
      .then((r) => (r.ok ? r.json() : []))
      .then((cmds: SlashCommand[]) => {
        if (!cancelled) setCommands(cmds);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, []);

  /** The ONE snapshot-save path (design C6): captures {route, convo, origin,
   * quiesced state} at call time from refs — safe to call from any frame,
   * from the visibilitychange handler, or from the cadence gate. Null/local
   * routes are never cached; every cached state is quiesced, so liveness
   * (running/command/status/pending) can never resurrect from the cache. */
  const saveSnapshot = useCallback((newState: AppState): void => {
    const route = profileRef.current;
    const id = newState.conversation?.id;
    if (!id || route === null || !cacheRef.current) return;
    savedRowsRef.current = { convo: id, rows: newState.chat?.messages?.length ?? 0 };
    const origin =
      machineByProfileRef.current.get(route) ??
      stableOriginForRoute(route, newState.catalog);
    void cacheRef.current.saveOpenedContent(
      route,
      id,
      origin, // stable origin for revocation cleanup
      quiesceAppStateForCache(newState as unknown as Record<string, unknown>),
    );
  }, []);

  useEffect(() => {
    const connect = () => {
      const ws = new WebSocket(wsUrl());
      wsRef.current = ws;
      // A replacement socket starts disarmed: its own first heartbeat arms it.
      lastHeardRef.current = null;

      ws.onopen = () => {
        // An open is NOT a connection: only `attached` marks the socket
        // connected, and neither the error nor the ladder resets here — a
        // failing remote that accepts and closes must keep the ladder growing.
        const sendAttach = () => {
          if (wsRef.current !== ws || ws.readyState !== 1) return;
          // First frame binds this socket to a session (or reconnects to it).
          // `profile` is the routing key — omitted when unknown, never dropped
          // once known (a reconnect after an error is also remote, G7).
          const attach: {
            type: "attach";
            convo: string | null;
            profile?: string;
            agent?: string;
            since?: Anchor;
          } = {
            type: "attach",
            convo: convoRef.current,
          };
          if (profileRef.current !== null) attach.profile = profileRef.current;
          const agent = attachAgentRef.current;
          if (agent !== null) {
            attach.agent = agent;
            attachAgentRef.current = null;
          }
          // Prove the prefix from the live state (reconnect) or the cold-boot
          // cache. A forced-full reconnect omits it so the server starts over.
          if (forceFullRef.current) {
            forceFullRef.current = false;
            announcedRef.current = null;
          } else {
            const current = stateRef.current;
            const messages = current?.chat?.messages;
            const epoch = current?.history_epoch;
            const anchor =
              current &&
              Array.isArray(messages) &&
              current.conversation?.id === convoRef.current &&
              typeof epoch === "number"
                ? anchorFor(messages, epoch)
                : null;
            if (anchor) {
              attach.since = anchor;
              // The server validates this cursor at attach: it IS the
              // announced base — cadence baseline and duplicate guard.
              announcedRef.current = anchor;
            } else {
              announcedRef.current = null;
            }
          }
          // Cursor n/epoch or absent — never the raw timestamp (a cursor
          // timestamp is a byte-exact string, not log material).
          diag(
            "info",
            "delta.attach",
            attach.since !== undefined
              ? { convo: convoRef.current, n: attach.since.n, epoch: attach.since.epoch }
              : { convo: convoRef.current },
          );
          ws.send(JSON.stringify(attach));
        };
        // The ONE bounded cache-load seam (C7): the binding's opened-content
        // read must land before the attach so `since` can ride it; a slow or
        // blocked read degrades to a full attach — never a held socket, never
        // a visible error. Reconnects of the same binding dedupe to the same
        // (already-resolved) promise inside `loadCachedBinding`.
        const cached = loadCachedBinding();
        let timer: number | undefined;
        const timeout = new Promise<void>((resolve) => {
          timer = window.setTimeout(() => {
            diag("info", "load.slow", { ms: CACHE_BOOT_TIMEOUT_MS });
            resolve();
          }, CACHE_BOOT_TIMEOUT_MS);
          bootTimerRef.current = timer;
        });
        void Promise.race([cached, timeout])
          .then(sendAttach, sendAttach)
          .finally(() => {
            if (timer !== undefined) window.clearTimeout(timer);
            if (bootTimerRef.current === timer) bootTimerRef.current = undefined;
          });
      };

      ws.onmessage = (ev) => {
        let msg;
        try {
          msg = JSON.parse(ev.data as string);
        } catch {
          return;
        }
        // Any frame proves the pipe is live; only a `heartbeat` arms the clock.
        lastHeardRef.current = heard(lastHeardRef.current, msg.type, Date.now());
        switch (msg.type) {
          case "ready":
            break;
          case "attached":
            // THE connection seam: this socket is provably bound to its
            // session. `connected` follows the attach, never the open.
            setConnected(true);
            // Arm the healthy dwell: if THIS socket is still current and open
            // after HEALTHY_DWELL_MS, the pipe is healthy — reset the ladder
            // and clear the error. An attach dying sooner keeps the ladder
            // growing (a flapping remote must not reset on every cycle).
            window.clearTimeout(dwellTimerRef.current);
            dwellTimerRef.current = window.setTimeout(() => {
              if (wsRef.current !== ws || ws.readyState !== 1) return;
              backoffRef.current = BASE_RECONNECT_MS;
              setError(null);
            }, HEALTHY_DWELL_MS);
            // A reply with a different id (fresh-fallback, a null attach's
            // mint) means nothing we hold describes it: a rebind.
            if (msg.convo === convoRef.current) bindConvo(msg.convo);
            else rebind(msg.convo);
            {
              // The held frame rides the attach that succeeds; clearing it
              // first makes a second `attached` a no-op.
              const held = pendingFrameRef.current;
              if (held !== null) {
                pendingFrameRef.current = null;
                ws.send(JSON.stringify(held));
              }
              // Flush a held control frame (stop/pause/resume) sent while the
              // socket was not OPEN. Only one control is held (the newest);
              // it is flushed exactly once after the attach that succeeds.
              const heldControl = pendingControlRef.current;
              if (heldControl !== null) {
                pendingControlRef.current = null;
                ws.send(JSON.stringify(heldControl));
              }
            }
            break;
          case "models_available":
            setModels(msg.models);
            setActiveAlias(msg.active);
            break;
          case "state": {
            const frame = msg.state as AppState;
            const messagesFrom = msg.messages_from as number | undefined;
            let newState: AppState;
            if (typeof messagesFrom === "number") {
              const merged = mergeSuffix(stateRef.current, frame, messagesFrom);
              if (!merged) {
                // Never paint a bare tail. This socket's base cannot be
                // proven (missing prefix, epoch change): reconnect without
                // `since` so the next frame is full. The reason is a
                // structured log, never a UI string.
                const prefix = stateRef.current?.chat?.messages;
                diag("warn", "delta.merge_failed", {
                  reason:
                    !Array.isArray(prefix)
                      ? "no_prefix"
                      : stateRef.current !== null &&
                          stateRef.current.history_epoch !== frame.history_epoch
                        ? "epoch_mismatch"
                        : messagesFrom > (prefix?.length ?? 0)
                          ? "from_beyond_prefix"
                          : "unmergeable",
                  have: prefix?.length ?? null,
                  from: messagesFrom,
                  epoch: stateRef.current?.history_epoch ?? null,
                  frame_epoch: frame.history_epoch ?? null,
                });
                forceFullRef.current = true;
                announcedRef.current = null;
                restartRef.current();
                return;
              }
              newState = merged;
            } else {
              // Rows/bytes/epoch of the wire payload — counts only, never the
              // message bodies.
              diag("debug", "delta.full_frame", {
                rows: frame.chat?.messages?.length ?? 0,
                bytes: (ev.data as string).length,
                epoch: frame.history_epoch ?? null,
              });
              newState = frame;
            }
            stateRef.current = newState;
            // A live frame for the current binding supersedes any cached
            // paint — and clears the generic load error (C8): real content
            // has arrived. The recovery detail lives in the logs only.
            if (newState.conversation?.id === convoRef.current) {
              liveArrivedRef.current = true;
              if (loadErrorRef.current) {
                diag("info", "load.recovered", {
                  convo: convoRef.current,
                  n: newState.chat?.messages?.length ?? 0,
                  epoch: newState.history_epoch ?? null,
                });
                setLoadError(false);
                // The pre-content failure's raw text must not reappear once
                // the generic banner clears — the raw banner only describes
                // errors that ARRIVE after live content.
                setError(null);
              }
            }
            // Route adoption (design §6.4 / C3): a null route adopts the
            // frame's selection when the catalogue marks it remote; a known
            // route is never overwritten. Adoption feeds EVERYTHING downstream
            // in this handler — cache writes, lastSeen, the URL, and the next
            // reconnect's attach (profileRef).
            const adopted = resolveProfileRoute(
              profileRef.current,
              frame.catalog ?? [],
              frame.selection ?? null,
            );
            if (adopted !== null && adopted !== profileRef.current) {
              diag("info", "route.adopted", { route: adopted, convo: convoRef.current });
              profileRef.current = adopted;
              setConvoInUrl(convoRef.current, adopted);
            }
            setState(newState);
            // Cache the live snapshot for a later switch-back (design §4.2).
            lastSeen.remember(profileRef.current, newState);
            // Keep the URL on the session's current conversation, which
            // `/model` / `/new` move under us.
            {
              const id = newState.conversation?.id;
              if (id && id !== convoRef.current) bindConvo(id);
            }
            // Moving anchor: derive the cursor from the EXACT applied
            // snapshot and announce it on THIS socket (additive frame — no
            // reconnect). An old server whose frame carries no
            // `history_epoch` paints full but never announces. A coalesced
            // frame can overshoot the cadence, so `anchorDue` fires on >=.
            const epoch = newState.history_epoch;
            const next =
              typeof epoch === "number"
                ? anchorFor(newState.chat?.messages ?? [], epoch)
                : null;
            const applied =
              (newState.chat?.messages?.length ?? 0) -
              (announcedRef.current?.n ?? 0);
            const ws = wsRef.current;
            if (
              next &&
              anchorDue(announcedRef.current, next, applied, ANCHOR_EVERY, typeof messagesFrom !== "number") &&
              ws &&
              ws.readyState === 1
            ) {
              ws.send(JSON.stringify(syncAnchorFrame(next)));
              announcedRef.current = next;
              diag("info", "delta.anchor", {
                after_full: typeof messagesFrom !== "number",
                n: next.n,
                epoch: next.epoch,
              });
            }
            // Checkpoint saves (design C6): settled frames save as before;
            // mid-turn frames save once every ANCHOR_EVERY newly observed
            // rows, so a crash never loses a whole turn. Both go through the
            // one quiescing save path; null/local routes stay uncached.
            const id = newState.conversation?.id;
            if (id && profileRef.current && cacheRef.current) {
              if (shouldCacheState(newState as unknown as Record<string, unknown>)) {
                saveSnapshot(newState);
              } else if (newState.is_running) {
                if (savedRowsRef.current.convo !== id) {
                  savedRowsRef.current = { convo: id, rows: 0 };
                }
                const observed =
                  (newState.chat?.messages?.length ?? 0) - savedRowsRef.current.rows;
                if (observed >= ANCHOR_EVERY) saveSnapshot(newState);
              }
            }
            break;
          }
          case "conversations_list": {
            // Shared remote conversation cache: partition by origin,
            // determine successful vs failed, merge cached+live, persist
            // successful per-origin snapshots.
            const items: CacheRow[] = msg.items ?? [];
            const machineStatuses: WireMachineStatus[] = msg.machines ?? [];
            const stableOf = (m: WireMachineStatus): string => m.stable_id ?? m.id;

            // Separate local rows (no machine) from remote rows (by origin)
            const rowsByOrigin: Record<string, CacheRow[]> = {};
            for (const row of items) {
              if (row.machine) {
                if (!rowsByOrigin[row.machine]) rowsByOrigin[row.machine] = [];
                rowsByOrigin[row.machine].push(row);
              }
            }
            // A row tagged with an origin proves that origin answered.
            const rowOrigins = Object.keys(rowsByOrigin);

            // Track stable origin per profile route for content-cache origin.
            for (const row of items) {
              if (row.profile && row.machine) {
                machineByProfileRef.current.set(row.profile, row.machine);
              }
            }

            // Successful = the origin's response answered this refresh (even
            // an empty list replaces its snapshot). Failed/offline = retain.
            const successful = new Set<string>();
            const failed = new Set<string>();
            for (const m of machineStatuses) {
              if (m.online) successful.add(stableOf(m));
              else failed.add(stableOf(m));
            }
            // Older frames may tag rows but omit a machine status for them.
            if (machineStatuses.length === 0) {
              for (const o of rowOrigins) successful.add(o);
            }
            for (const o of rowOrigins) {
              if (!failed.has(o)) successful.add(o);
            }
            const replacedOrigins = Array.from(successful);

            // Merge live rows with the per-origin cache snapshots. When no
            // origins failed, this is a pure sort/cap/dedupe of the live rows
            // (the server caps per source, not the aggregate). Always paints
            // through the merge contract for consistent order and cap.
            const cache = cacheRef.current;
            const paint = (cachedByOrigin: Record<string, CacheRow[]> = {}) => {
              setConversations(
                mergeListing({ live: items, cachedByOrigin, replacedOrigins, limit: 100 }),
              );
            };
            paint();
            setConversationsError(msg.error ?? null);
            setMachines(machineStatuses);

            // Load cached snapshots for failed origins, merge, repaint.
            if (failed.size > 0 && cache) {
              const origins = Array.from(failed);
              void (async () => {
                const cachedByOrigin: Record<string, CacheRow[]> = {};
                for (const origin of origins) {
                  const cached = await cache.getOriginList(origin);
                  if (cached) cachedByOrigin[origin] = cached;
                }
                if (Object.keys(cachedByOrigin).length > 0) {
                  paint(cachedByOrigin);
                }
              })();
            }

            // Persist successful per-origin snapshots (empty replaces too).
            if (cache) {
              for (const origin of successful) {
                void cache.saveOriginList(origin, rowsByOrigin[origin] ?? []);
              }
            }
            break;
          }
          case "dir_listing":
            setDirListing({
              path: msg.path,
              parent: msg.parent,
              entries: msg.entries,
              error: msg.error,
            });
            break;
          case "recent_dirs":
            setRecentDirs(msg.dirs);
            break;
          case "error":
            // The server's raw message is log material only (it can carry a
            // route or host); the UI shows the ONE generic copy instead.
            diag("error", "load.error", {
              convo: convoRef.current,
              route: profileRef.current,
              message: msg.message,
            });
            setError(msg.message);
            // Before any live content the failed load IS the conversation's
            // state: raise the generic banner. A fresh null-convo chat has
            // nothing to load, and an error AFTER content keeps the existing
            // raw-error behavior (out of scope for C8).
            if (convoRef.current !== null && !liveArrivedRef.current) {
              setLoadError(true);
            }
            break;
          case "heartbeat":
            break;
          case "no_local_profile":
            // Zero-local config: nothing to attach to. Detach handlers so the
            // subsequent server-side close doesn't trigger a reconnect loop.
            setNoLocal(true);
            drop();
            break;
        }
      };

      ws.onclose = (ev) => {
        // Only unasked closes reach here: every intentional close goes
        // through drop(), which detaches the handlers before closing.
        // A dead pipe before the first live content IS the load failing —
        // raise the generic banner (reconnect + live frame clear it).
        diag("warn", "socket.closed", {
          code: ev?.code ?? null,
          hadLive: liveArrivedRef.current,
          intentional: false,
        });
        if (convoRef.current !== null && !liveArrivedRef.current) {
          setLoadError(true);
        }
        setConnected(false);
        scheduleReconnect();
      };

      ws.onerror = () => {
        ws.close();
      };
    };

    const scheduleReconnect = () => {
      // Reconnect with capped exponential backoff. The ladder resets only on
      // a healthy attach or an explicit restart — never on an open.
      const delay = backoffRef.current;
      backoffRef.current = Math.min(delay * 2, MAX_RECONNECT_MS);
      reconnectTimerRef.current = window.setTimeout(connect, delay);
    };

    const drop = () => {
      window.clearTimeout(reconnectTimerRef.current);
      // No timer may outlive the socket/component (the liveness invariant).
      window.clearTimeout(bootTimerRef.current);
      bootTimerRef.current = undefined;
      window.clearTimeout(dwellTimerRef.current);
      dwellTimerRef.current = undefined;
      const ws = wsRef.current;
      if (ws) {
        // Detach before close: the queued close event must not reach a
        // replaced socket's handlers and schedule a duplicate dial.
        diag("info", "socket.closed", {
          hadLive: liveArrivedRef.current,
          intentional: true,
        });
        ws.onopen = ws.onmessage = ws.onclose = ws.onerror = null;
        ws.close();
      }
      setConnected(false);
    };

    const restart = () => {
      backoffRef.current = BASE_RECONNECT_MS;
      drop();
      connect();
    };

    restartRef.current = restart;

    const kick = () => {
      // A "we are back" signal: any non-OPEN socket (or a stale OPEN one)
      // is suspect — a suspended browser's socket is usually dead in place.
      if (
        shouldReconnect("kick", wsRef.current?.readyState ?? null, lastHeardRef.current, Date.now())
      ) {
        restart();
      }
    };

    const onVisibilityChange = () => {
      if (document.visibilityState === "visible") kick();
      else {
        // Hidden: checkpoint whatever is on screen NOW, below or above the
        // cadence — a backgrounded browser must not cost the open turn.
        const current = stateRef.current;
        if (current) saveSnapshot(current);
      }
    };
    const onPageshow = (ev: PageTransitionEvent) => {
      // A bfcache restore: the socket survived neither the navigation nor the cache.
      if (ev.persisted) kick();
    };
    const onOnline = () => kick();
    const onResume = () => kick();
    const onOffline = () => {
      drop();
      scheduleReconnect();
    };

    // Wall-clock staleness, not a tick count: a suspended tab wakes with a
    // large Date.now() gap and the first tick after it sees a dead socket.
    const tick = () => {
      if (
        document.visibilityState === "visible" &&
        shouldReconnect("tick", wsRef.current?.readyState ?? null, lastHeardRef.current, Date.now())
      ) {
        restart();
      }
    };
    const watchdog = window.setInterval(tick, WATCHDOG_TICK_MS);

    document.addEventListener("visibilitychange", onVisibilityChange);
    window.addEventListener("pageshow", onPageshow);
    window.addEventListener("online", onOnline);
    window.addEventListener("peakbot-resume", onResume);
    window.addEventListener("offline", onOffline);

    connect();

    return () => {
      document.removeEventListener("visibilitychange", onVisibilityChange);
      window.removeEventListener("pageshow", onPageshow);
      window.removeEventListener("online", onOnline);
      window.removeEventListener("peakbot-resume", onResume);
      window.removeEventListener("offline", onOffline);
      window.clearInterval(watchdog);
      window.clearTimeout(reconnectTimerRef.current);
      drop();
    };
  }, [bindConvo, rebind, lastSeen, saveSnapshot, loadCachedBinding, setLoadError]);

  // Re-attach to another conversation: bind the id, then restart at once.
  // Closing the old socket detaches from (but does not kill) its session; the
  // fresh connect's `attach` frame joins the target — sharing it if live,
  // resuming it from disk if not. restart() cancels the pending backoff
  // reconnect and detaches the old socket's handlers first, so a switch can
  // never leave two sockets (or a stale `onclose` scheduling a third).
  // `profile`/`agent` are the chip's reattach (design §6.4): same convo with
  // a new profile still re-attaches, and the agent rides that one attach.
  const switchConvo = useCallback(
    (
      id: string | null,
      profile?: string | null,
      agent?: string,
      firstFrame?: { type: string; [key: string]: unknown },
    ) => {
      const profileChanged = profile !== undefined && profile !== profileRef.current;
      if (id === convoRef.current && !profileChanged && agent === undefined) return;
      rebind(id, profile);
      attachAgentRef.current = agent ?? null;
      // Every switch overwrites the held frame, so a verb can never ride
      // into a conversation the user did not ask for.
      pendingFrameRef.current = firstFrame ?? null;
      // A held control is dropped: a stop/pause/resume sent for the previous
      // conversation must not reach the new one.
      pendingControlRef.current = null;
      restartRef.current();
    },
    [rebind],
  );

  // One immediate attempt now, superseding any pending backoff retry and
  // resetting the ladder — the same `restart` the resume kicks use.
  const reconnect = useCallback(() => {
    restartRef.current();
  }, []);

  return {
    connected,
    loadError,
    state,
    models,
    activeAlias,
    conversations,
    conversationsError,
    machines,
    commands,
    dirListing,
    recentDirs,
    noLocal,
    error,
    send,
    convo,
    switchConvo,
    reconnect,
  };
}
