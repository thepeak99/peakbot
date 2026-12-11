// Mobile "Chats home" glue (design §3.4): two screens over the one shared
// socket, list refreshes, the unread fold, last-chat persistence and the
// refused-resume fallback. Returns `null` outside the Tauri mobile shell.

import { useCallback, useEffect, useRef, useState } from "react";
import { isMobile } from "./desktop";
import { useBackDismiss } from "./useBackDismiss";
import { foldActivity, NO_ACTIVITY, type Activity } from "./chatList";
import { diag } from "./diag";
import { clearLandOnChats, peekLandOnChats, saveLastChat } from "./mobileStorage";
import { profileFromUrl, resolveProfileRoute, type ConversationSummary } from "./state";
import type { AgentConnection } from "./useAgent";

export type Screen = "chats" | "conversation";

export interface MobileChatsApi {
  screen: Screen;
  /** A `conversations_list` has arrived since mount. */
  loaded: boolean;
  unread: ReadonlySet<string>;
  open(convo: string, profile: string | null): void;
  /** null = the server-default machine; a profile name = that machine's. */
  newChat(profile: string | null): void;
  showChats(): void;
}

export function useMobileChats(
  agent: AgentConnection,
  onNotice: (message: string) => void,
): MobileChatsApi | null {
  // The shell never changes during the page's life, so hooks stay unconditional
  // and only the effects are gated.
  const [enabled] = useState(isMobile);
  // P4 — honor the land-on-Chats marker: if set, open on the Chats list
  // instead of the last conversation. Peek is pure (StrictMode safe); clear
  // in an effect so the marker is consumed exactly once.
  const [landOnChats] = useState(() => enabled && peekLandOnChats(window.sessionStorage));
  const [screen, setScreen] = useState<Screen>(landOnChats ? "chats" : "conversation");
  useEffect(() => {
    if (landOnChats) clearLandOnChats(window.sessionStorage);
  }, [landOnChats]);
  // Folded running/unread, derived from each fresh conversations array. State
  // (not a ref) so a changed fold re-renders; `loaded` flips on the first list
  // that arrives after mount.
  const [activity, setActivity] = useState<Activity>(NO_ACTIVITY);
  const [loaded, setLoaded] = useState(false);
  const listRef = useRef<readonly ConversationSummary[] | null>(null);
  // A refused resume falls back exactly once; the flag (not the condition)
  // guards it, since the re-attach is what clears the triggering state.
  const refusedRef = useRef(false);
  const agentRef = useRef(agent);
  useEffect(() => {
    agentRef.current = agent;
  });

  // The refresh triggers read the visible screen live; only Chats refreshes.
  const screenRef = useRef<Screen>(screen);
  useEffect(() => {
    screenRef.current = screen;
  });

  // ONE 500ms minimum-gap coalescer for every list-refresh trigger. The
  // burst that matters is the boot storm: mounting straight into the list
  // (land-on-Chats, post-login restart) while the socket attaches and the
  // app foregrounds fires every trigger at once. The boot entry ARMS the
  // window — its send IS the coalesced request and the same-burst signals
  // are swallowed. A user navigation into the list is deliberate: it sends
  // at once and arms nothing. The window timer never outlives the component.
  const listWindowRef = useRef(false);
  const listTimerRef = useRef<number | undefined>(undefined);
  const requestList = useCallback(() => {
    agentRef.current.send({ type: "request_conversations" });
  }, []);
  const openWindow = useCallback(() => {
    listWindowRef.current = true;
    window.clearTimeout(listTimerRef.current);
    listTimerRef.current = window.setTimeout(() => {
      listWindowRef.current = false;
    }, 500);
  }, []);
  const requestListCoalesced = useCallback(() => {
    if (listWindowRef.current) return;
    requestList();
  }, [requestList]);
  useEffect(() => () => window.clearTimeout(listTimerRef.current), []);

  // One refresh per entry into the list, whether by "‹ Chats" or by OS Back.
  // The mount entry is the boot storm's first trigger: it sends AND arms the
  // window; every later entry is a deliberate navigation that sends at once.
  const bootEntryRef = useRef(true);
  useEffect(() => {
    if (!enabled) return;
    const boot = bootEntryRef.current;
    bootEntryRef.current = false;
    if (screen === "chats") {
      requestList();
      if (boot) openWindow();
    }
  }, [enabled, screen, requestList, openWindow]);

  // A bound conversation is the one to resume next boot; a null binding saves
  // nothing so a fresh chat never overwrites the stored last chat. The stored
  // profile is the RESOLVED route (C4): the URL's when known, else the frame
  // selection's when the catalogue marks it remote — so the next boot resumes
  // on the right machine. Re-runs on state changes so a late route adoption
  // is captured; local/global selections resolve to null (uncached).
  // Deduped on the saved (convo, profile) pair: every state frame changes
  // `agent.state` identity, but only a changed value deserves a storage write.
  const lastChatKeyRef = useRef<string | null>(null);
  useEffect(() => {
    if (!enabled || agent.convo === null) return;
    const convo = agent.convo;
    const profile = resolveProfileRoute(
      profileFromUrl(),
      agent.state?.catalog ?? [],
      agent.state?.selection ?? null,
    );
    const key = `${convo}\u0000${profile ?? ""}`;
    if (lastChatKeyRef.current === key) return;
    lastChatKeyRef.current = key;
    saveLastChat(window.localStorage, { convo, profile });
  }, [enabled, agent.convo, agent.state]);

  // A connect/reconnect edge refreshes the list only while it is on screen.
  const wasConnected = useRef(agent.connected);
  useEffect(() => {
    if (!enabled) return;
    const edge = agent.connected && !wasConnected.current;
    wasConnected.current = agent.connected;
    if (edge && screenRef.current === "chats") requestListCoalesced();
  }, [enabled, agent.connected, requestListCoalesced]);

  // A visible list refreshes when the app returns to the foreground.
  useEffect(() => {
    if (!enabled) return;
    const onVisible = () => {
      if (document.hidden || screenRef.current !== "chats") return;
      requestListCoalesced();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => document.removeEventListener("visibilitychange", onVisible);
  }, [enabled, requestListCoalesced]);

  // A visible list refreshes when the attached turn ends.
  const wasRunning = useRef(agent.state?.is_running ?? false);
  useEffect(() => {
    if (!enabled) return;
    const running = agent.state?.is_running ?? false;
    const ended = wasRunning.current && !running;
    wasRunning.current = running;
    if (ended && screenRef.current === "chats") requestListCoalesced();
  }, [enabled, agent.state, requestListCoalesced]);

  // Each fresh conversations array is folded against the chat on screen; the
  // mount-time array only sets the baseline and leaves `loaded` false.
  useEffect(() => {
    if (!enabled) return;
    const list = agent.conversations;
    if (listRef.current === list) return;
    const first = listRef.current === null;
    listRef.current = list;
    const viewing = screen === "conversation" ? agent.convo : null;
    setActivity((prev) => foldActivity(prev, list, viewing));
    if (!first) setLoaded(true);
  }, [enabled, agent.conversations, screen, agent.convo]);

  // A stored chat the server refuses to reopen (no state, an error, a bound
  // convo): tell the user and re-attach to a fresh chat, exactly once. The
  // fallback is LOCAL-only — a remote/cloud route's refusal belongs to the
  // machine (the outage copy owns the recovery), so it never re-attaches.
  useEffect(() => {
    if (!enabled) return;
    if (agent.state !== null || agent.error === null || agent.convo === null) return;
    if (profileFromUrl() !== null) return;
    if (refusedRef.current) return;
    refusedRef.current = true;
    // Generic copy in the UI — the raw server error belongs in the console
    // (diagnostics), never in the notice. The full original error is logged
    // with route/convo context; no secrets (a URL can carry the token).
    diag("error", "chat.resume_refused", {
      convo: agent.convo,
      // The refusal fires only with `state === null`, so the URL's profile
      // (possibly null) is the only route this client can know yet.
      route: profileFromUrl(),
      message: agent.error,
    });
    onNotice("Couldn't reopen your last chat");
    agentRef.current.switchConvo(null, null);
  }, [enabled, agent.state, agent.error, agent.convo, onNotice]);

  // A failed route settles the list's loading state: no conversations array
  // will ever arrive for a refused/dead route, so without this the spinner
  // would spin forever (the outage left the list stuck on "Loading chats…").
  useEffect(() => {
    if (!enabled) return;
    if (agent.state === null && agent.error !== null) setLoaded(true);
  }, [enabled, agent.state, agent.error]);

  const showChats = useCallback(() => setScreen("chats"), []);
  useBackDismiss(enabled && screen === "conversation", showChats);

  const open = useCallback((convo: string, profile: string | null) => {
    if (convo !== agentRef.current.convo) agentRef.current.switchConvo(convo, profile);
    setScreen("conversation");
  }, []);

  const newChat = useCallback((profile: string | null) => {
    agentRef.current.switchConvo(null, profile);
    setScreen("conversation");
  }, []);

  if (!enabled) return null;
  const unread = activity.unread;
  return {
    screen,
    loaded,
    unread,
    open,
    newChat,
    showChats,
  };
}
