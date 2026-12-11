// Wire types — an exact mirror of the serialized Rust `AppState`
// (src/ui/app_state.rs) and the `src/ui/wire.rs` protocol envelopes.
// Field names match serde output verbatim (snake_case, lowercase enums).
// The adapter (`adapt.ts`) maps these into the camelCase view types the
// components consume.

import type { CatalogProfile, Selection } from "./types";

export type WireRole =
  | "user"
  | "agent"
  | "system"
  | "toolcall"
  | "toolresult"
  | "summary";

export interface WireMessageSource {
  kind: "human" | "background" | "sub_agent";
  proc_ids?: number[];
  role?: string; // present when kind === "sub_agent"
}

/** A stored upload reference (src/attachments.rs `Attachment`) — never bytes. */
export interface WireAttachment {
  id: string;
  convo: string;
  name: string;
  mime: string;
  size: number;
  kind: "image" | "file";
}

/** Server upload limits (`uploads:` config), carried on every state frame. */
export interface UploadLimits {
  max_file_mb: number;
  max_files: number;
}

export interface WireChatMessage {
  role: WireRole;
  content?: string;
  timestamp: string; // ISO 8601
  tool_name?: string;
  // Survives server projection only for file tools (path), delegate (role,
  // parent_task_id), and todo (verbatim). See project_tool_args in
  // src/ui/web/mod.rs.
  tool_args?: string;
  call_id?: string;
  compacted?: boolean;
  source?: WireMessageSource;
  /** Anthropic thinking blocks carried verbatim when `display_reasoning` is on
   * (server-side gate, src/state/state_manager.rs). Only the display-shaped
   * text reaches the browser — signatures and Redacted payloads are stripped
   * at the wire serializer (src/ui/app_state.rs `serialize_thinking_for_wire`),
   * and the whole field is omitted when empty. A message without `thinking`
   * is the default (no `display_reasoning` or no blocks); absent ⇔ empty for
   * the renderer. */
  thinking?: { text: string }[];
  /** User-message attachments; omitted by the server when empty. */
  attachments?: WireAttachment[];
}

export interface WireChat {
  messages: WireChatMessage[];
  auto_scroll: boolean;
  scroll_offset: number;
}

export type WireTodoStatus =
  | "pending"
  | "in_progress"
  | "completed"
  | "cancelled";

export interface WireTodoItem {
  id: number;
  text: string;
  status: WireTodoStatus;
}

export interface WireTodo {
  visible: boolean;
  items: WireTodoItem[];
}

export interface WireLaneStat {
  lane: string;
  input_tokens: number;
  output_tokens: number;
  api_calls: number;
  /** Model alias behind this lane. Optional so old snapshots parse. */
  model?: string;
  cost: number;
}

export interface WireStats {
  total_input_tokens: number;
  total_output_tokens: number;
  total_api_calls: number;
  total_cost: number;
  /** Per-lane breakdown (orchestrator + sub-agent roles). Optional so old
   * wire snapshots parse cleanly; empty until the first lane-attributed
   * request. */
  lanes?: WireLaneStat[];
  model: string;
  provider_name: string;
  model_alias: string;
}

export interface WireContext {
  current_usage: number;
  window_size: number;
  compaction_enabled: boolean;
  compaction_threshold: number;
}

export interface WireWelcome {
  provider_name: string;
  model: string;
  max_tokens: number;
  builtin_tools_count: number;
  mcp_tools_count: number;
  skills_count: number;
  searxng_enabled: boolean;
  searxng_url?: string | null;
  cost_tracking_enabled: boolean;
  compaction_enabled: boolean;
  compaction_threshold: number;
  compaction_keep_recent: number;
  conversation_persistence_enabled: boolean;
  cwd: string;
  /** Optional so old wire snapshots (pre-v0.14) parse cleanly. */
  peakbot_version?: string;
}

export interface WireBgSummary {
  id: number;
  command: string;
  label?: string | null;
  status: string;
  exit_code?: number | null;
}

export interface WireBg {
  running_count: number;
  recent_summaries: WireBgSummary[];
}

/** Pause lifecycle of a running sub-agent, as observed by UIs
 * (src/ui/app_state.rs `PauseState`, lowercase serde). */
export type WirePauseState = "running" | "pausing" | "paused";

/** The currently-running sub-agent invocation (src/ui/app_state.rs
 * `SubAgentRun`), carried on `AppState.sub_agent`. */
export interface WireSubAgentRun {
  /** The sub-agent's role name (e.g. "researcher"). */
  role: string;
  /** Whether this sub-agent honors pause requests. Non-pausable sub-agents
   * (e.g. mid-tool-call with no safe checkpoint) hide the Pause button. */
  pausable: boolean;
  /** Current pause lifecycle state. */
  pause: WirePauseState;
}

// BashPanelState is an internally-tagged enum (`kind`).
export type WireBashPanel =
  | { kind: "idle" }
  | { kind: "running"; command: string; pid: number; started_at: string; tail: string[] }
  | { kind: "finished"; command: string; exit_code: number; duration_secs: number; tail: string[] };

export interface WireConversationMeta {
  id?: string;
  name?: string;
}

export interface AppState {
  chat: WireChat;
  todo: WireTodo;
  stats: WireStats;
  context: WireContext;
  /** Current conversation info */
  conversation: WireConversationMeta | null;
  /** Durable lineage token of the current conversation; absent on old
   * servers/snapshots (no delta cursor can be formed). */
  history_epoch?: number;
  is_running: boolean;
  /** A slash command (the Command arm, and the SwitchModel/ChangeCwd/Select
   * arms that also set_running) is executing — WITHOUT a user turn in
   * flight. True while e.g. /compact runs, false after. Optional: old
   * snapshots parse (absent → false). The App computes
   * `turnInFlight = is_running && !command_running` for focus mode —
   * `is_running` alone must NOT hide a finished answer during a command. */
  command_running?: boolean;
  is_loading: boolean;
  /** Two-stage stop: a graceful (first-press) Stop is pending — the in-flight
   * tool call finishes, then the turn ends. Drives the Composer's Stop
   * label and the TopBar's pending sentence. Optional: old snapshots parse. */
  stop_pending?: boolean;
  /** Messages typed during a busy turn, queued but not yet dequeued by the
   * agent loop. Drives the "⏳ N queued" hint (issue #123 — counter only;
   * per-message deletion needs a queue refactor still to come). */
  pending_input_count?: number;
  welcome: WireWelcome | null;
  /** Transient agent phase label ("Compacting memory.md...", tool names, retries).
   *  Set by the backend via set_status; only meaningful while is_running. Shared slot with tool-call names. */
  status_message?: string | null;
  exit_requested: boolean;
  bg: WireBg;
  bash_panel: WireBashPanel;
  /** The profiles this install declares, in catalog order (repo first) —
   * the §8.7 wire projection (src/config/resolve.rs `ProfileInfo`). An empty
   * catalogue means no profiles are configured. Optional so old wire
   * snapshots parse; the safe default is `[]`. */
  catalog?: WireProfileInfo[];
  /** The (profile, agent) this conversation is bound to. Mutable only
   * before the first turn; everything downstream derives from it. Optional
   * so old wire snapshots parse; absent reads as "no selection" (the
   * adapter normalises it to null). */
  selection?: WireSelection;
  /** True under a boot `--profile` pin — the profile is frozen for the life
   * of the session. Optional so old wire snapshots parse; absent is
   * unpinned. */
  profile_pinned?: boolean;
  /** Derived server-side: `!profile_pinned` (§8.7). Optional so old wire
   * snapshots parse; absent is treated as "settings available". */
  settings_available?: boolean;
  /** The currently-running sub-agent, if any, and its pause status. Absent
   * (`#[serde(default)]` on the Rust side) in pre-pause-subagents snapshots —
   * the adapter normalises absent to null (adapt.ts `adaptSubAgent`). */
  sub_agent?: WireSubAgentRun | null;
  /** Server-computed subset of the canonical drawer-tab order the client
   * should render. Optional so old wire snapshots parse; an absent field
   * means "no rule yet" — show every tab (see `tabs.ts` filterTabs). */
  visible_tabs?: string[];
  /** Whether the active model takes image input; drives the chip ⚠. Optional
   * so old snapshots parse (absent → treated as vision-capable, no ⚠). */
  supports_vision?: boolean;
  /** Upload limits for the client-side pre-checks. */
  upload_limits?: UploadLimits;
}

/** A sub-agent of a catalog agent (src/config/resolve.rs `SubagentInfo`).
 * `inherited` is derived server-side: the sub-agent's model alias equals
 * the agent's. */
export interface WireSubagentInfo {
  name: string;
  model: string;
  inherited: boolean;
}

/** An agent of a catalog profile (src/config/resolve.rs `AgentInfo`). */
export interface WireAgentInfo {
  name: string;
  model: string;
  subagents: WireSubagentInfo[];
}

/** The 8-slot per-profile accent palette (src/config/file.rs `TabColor`,
 * design §4.2). The order is the server's `derived` contract. */
export type TabColor =
  | "red"
  | "orange"
  | "yellow"
  | "green"
  | "teal"
  | "blue"
  | "purple"
  | "pink";

/** A profile in the catalog (src/config/resolve.rs `ProfileInfo`) — the §8.7
 * wire projection of a config profile, carried on `AppState.catalog`. */
export interface WireProfileInfo {
  name: string;
  origin: "repo" | "global" | "remote";
  overrides_global: boolean;
  agents: WireAgentInfo[];
  /** Resolved accent (RP8: always set server-side, `ui.color` else
   * derived from the name). Optional so old wire snapshots parse. */
  color?: TabColor;
  /** Remote origin `scheme://host[:port]`; null = this device. Absent (old
   * server) reads as local. Never carries a token or pin. */
  machine?: string | null;
}

/** One remote server's reachability in a `conversations_list` frame
 * (src/ui/wire.rs `MachineStatusWire`); remote servers only. */
export interface WireMachineStatus {
  id: string;
  online: boolean;
  /** Stable cache key: origin URL for direct, `cloud://<DeviceId>` for
   * cloud. `id` is display-only (origin or device slug). */
  stable_id?: string;
}

/** The (profile, agent) a conversation is bound to (src/config/resolve.rs
 * `Selection`), carried on `AppState.selection`. */
export interface WireSelection {
  profile: string;
  agent: string;
  /** Subagent → model alias, overridden subagents only. Omitted from JSON
   * when empty (Rust `skip_serializing_if`); absent reads as "none". */
  subagent_models?: Record<string, string>;
}

// ── Protocol envelopes (src/ui/wire.rs) ───────────────────────────────

/** Prefix cursor for delta sync (src/ui/wire.rs `AttachCursor`). */
export interface Anchor {
  /** Prefix length (>= 1). */
  n: number;
  /** Exact raw wire timestamp of message `n - 1` (never Date.parse'd). */
  timestamp: string;
  /** Durable conversation lineage token. */
  epoch: number;
}

export interface ModelInfo {
  alias: string;
  provider_name: string;
  model_name: string;
  context_size: number;
}

export interface ConversationSummary {
  id: string;
  name: string;
  updated_at: string;
  message_count: number;
  model: string;
  active: boolean;
  /** An agent turn is in flight in the live session (absent on older servers). */
  running?: boolean;
  /** The config profile this conversation is bound to (design T1, §6.1).
   * `null`/absent = a legacy profile-less conversation. */
  profile?: string | null;
  /** The stable origin of this row: `null` for local, the remote URL for
   * direct connections, `cloud://<DeviceId>` for cloud. Used by the shared
   * conversation cache for per-origin snapshotting and retention. */
  machine?: string | null;
}

// One entry in a `dir_listing` reply (src/ui/wire.rs DirEntryWire).
export interface DirEntry {
  name: string;
  is_dir: boolean;
  /** Server-composed absolute path of this entry (listing path + name,
   * platform separator). Sent back verbatim as the next `list_dir`
   * payload — the client never composes paths itself. */
  full_path: string;
}

// A `dir_listing` reply payload (the frame minus its `type` tag).
export interface DirListing {
  path: string;
  parent: string | null;
  entries: DirEntry[];
  error: string | null;
}

// Served by `GET /commands` (src/ui/ui_trait.rs::SlashCommand). The single
// source of truth for the composer's slash palette; fetched once on load.
export interface SlashCommand {
  name: string;
  description: string;
  takes_args: boolean;
}

export type OutboundMessage =
  | { type: "ready"; v?: number }
  | { type: "attached"; convo: string }
  | { type: "models_available"; active: string; models: ModelInfo[] }
  | {
      type: "state";
      state: AppState;
      /** Suffix frame: `state.chat.messages` holds only rows from this
       * prefix length. Absent = full frame (old server / no anchor). */
      messages_from?: number;
    }
  | {
      type: "conversations_list";
      items: ConversationSummary[];
      /** Remote machine statuses; omitted by servers with no remotes. */
      machines?: WireMachineStatus[];
      error?: string;
    }
  | {
      type: "dir_listing";
      path: string;
      parent: string | null;
      entries: DirEntry[];
      error: string | null;
    }
  /** Reply to `request_recent_dirs`: most-recently-used directories,
   * newest-first, deduped, existing dirs only, current cwd excluded, max 8. */
  | { type: "recent_dirs"; dirs: string[] }
  | { type: "error"; message: string }
  /** Server liveness beat; arms the SPA watchdog (see liveness.ts). */
  | { type: "heartbeat" };

export type InboundMessage =
  | {
      type: "attach";
      convo: string | null;
      profile?: string;
      agent?: string;
      /** Cached-prefix cursor; absent/malformed = full attach. */
      since?: Anchor;
      /** Set only by a server-side relay; the SPA never sends it. */
      relayed?: boolean;
    }
  | { type: "sync_anchor"; since: Anchor }
  | { type: "send_message"; text: string; attachments?: string[] }
  | { type: "stop" }
  /** Request the running (pausable) sub-agent pause at its next checkpoint.
   * Idempotent — the backend ignores it when nothing is running. */
  | { type: "pause" }
  /** Resume a paused (or pausing) sub-agent. Idempotent. */
  | { type: "resume" }
  | { type: "switch_model"; alias: string }
  | { type: "switch_cwd"; path: string }
  /** Bind this conversation to a (profile, agent) pair — the single
   * selection frame that replaces `select_pipeline` / `select_profile`
   * (0.24 cutover, src/ui/wire.rs `Select`). The backend enforces the
   * pre-first-turn lock. `model` (orchestrator alias) and
   * `subagent_models` (subagent → alias) are the full desired team setup;
   * both are omitted when unset. */
  | {
      type: "select";
      profile: string;
      agent: string;
      model?: string;
      subagent_models?: Record<string, string>;
    }
  | { type: "list_dir"; path: string }
  | { type: "request_recent_dirs" }
  | { type: "request_conversations" }
  | { type: "kill_session"; convo: string; profile?: string }
  | { type: "shutdown" };

/** Build a `select` inbound frame — the single selection frame (0.24
 * cutover, src/ui/wire.rs `Select`). Exists as a named export so the call
 * site is unit testable without mounting the socket. Emits `model` only
 * when given and `subagent_models` only when non-empty, so
 * `select("dev", "team")` is exactly `{type:"select",profile:"dev",agent:"team"}`.
 * The map is copied, never aliased from the caller. */
export function select(
  profile: string,
  agent: string,
  models: { model?: string; subagentModels?: Record<string, string> } = {},
): InboundMessage {
  const frame: {
    type: "select";
    profile: string;
    agent: string;
    model?: string;
    subagent_models?: Record<string, string>;
  } = { type: "select", profile, agent };
  if (models.model) frame.model = models.model;
  if (models.subagentModels && Object.keys(models.subagentModels).length > 0) {
    frame.subagent_models = { ...models.subagentModels };
  }
  return frame;
}

// ── Remote-profile routing (design §6.4) ──────────────────────────────

export const isRemote = (profile: string | null, catalog: readonly CatalogProfile[]): boolean =>
  profile !== null && catalog.find((p) => p.name === profile)?.origin === "remote";

/** A pick on the chip either rewrites this socket's selection ("select") or
 * needs a fresh socket on the other server ("reattach"). Reattach iff the
 * profile changes and at least one side is remote (remote→remote across two
 * remotes reattaches too); a profile missing from the catalogue counts as
 * local. */
export function chipAction(
  current: Selection,
  target: Selection,
  catalog: readonly CatalogProfile[],
): "select" | "reattach" {
  if (target.profile === current.profile) return "select";
  return isRemote(current.profile, catalog) || isRemote(target.profile, catalog)
    ? "reattach"
    : "select";
}

/** URL prefix of the local `/r/<L>` proxy for a remote profile, else "". */
export function apiBase(profile: string | null, catalog: readonly CatalogProfile[]): string {
  return profile && isRemote(profile, catalog) ? `/r/${encodeURIComponent(profile)}` : "";
}

export function profileFromUrl(): string | null {
  // `?profile=` (empty) reads as absent, not as a route named "".
  return new URLSearchParams(window.location.search).get("profile") || null;
}

/** Resolve this socket's profile route (design §6.4 adoption rule):
 * a known non-empty route is RETAINED, never overwritten by a selection;
 * a null route adopts `selection.profile` only when the catalogue marks
 * that profile `origin: "remote"` — local/global selections stay null and
 * are intentionally not cached. The relay already rewrites the remote's
 * `selection.profile` to the local route name (src/ui/web/remote/relay.rs),
 * so adoption is correct for relays too. Structurally loose on purpose:
 * wire (`AppState.catalog`/`selection`) and view shapes both feed it. */
export function resolveProfileRoute(
  profile: string | null,
  catalog: readonly { name: string; origin: string }[] | undefined,
  selection: { profile: string } | null | undefined,
): string | null {
  if (profile) return profile; // known = non-null; retained as-is
  const wanted = selection?.profile;
  if (!wanted) return null;
  const remote = catalog?.some((p) => p.name === wanted && p.origin === "remote");
  return remote ? wanted : null;
}

/** Write `?convo`/`?profile` into the address bar without a navigation
 * (idempotent per param). `null` removes the param. */
export function setConvoInUrl(convo: string | null, profile: string | null): void {
  const url = new URL(window.location.href);
  let changed = false;
  for (const [key, value] of [["convo", convo], ["profile", profile]] as const) {
    if (value === null) {
      if (url.searchParams.has(key)) {
        url.searchParams.delete(key);
        changed = true;
      }
    } else if (url.searchParams.get(key) !== value) {
      url.searchParams.set(key, value);
      changed = true;
    }
  }
  if (changed) window.history.replaceState(null, "", url);
}
