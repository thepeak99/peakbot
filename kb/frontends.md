# Frontends — Web, TUI, Stdio

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/ui/wire.rs`, `src/ui/web/mod.rs`, `src/ui/ui_trait.rs`, `web/src/`, `src/ui/repl/mod.rs`, `src/ui/stdio/mod.rs`

---

## Summary

PeakBot ships five user-facing surfaces over one shared agent controller: the web UI (the default when `peakbot` runs with no flag), the ratatui TUI (`--tui`), the NDJSON stdio protocol (`--stdio`), the Tauri desktop shell, and the Tauri mobile shell. The last two embed the same web UI/SPA and add native framing; they are documented in `desktop.md` and `mobile.md`. This file owns the shared wire contract (`UiAction` in, `AppState` snapshots out), the complete web route table, the WebSocket/delta protocol, the SPA map, the settings/first-run surfaces, and the exact slash-command list.

---

## Frontends

| Surface | Entry point | Session model | Notes |
|---|---|---|---|
| Web (default) | `peakbot` | One session per conversation (sticky, `?convo=`); reaped only when idle | Serves the embedded SPA + `/ws`; token/TLS in `security.md` |
| TUI | `peakbot --tui` | Exactly one session | ratatui; logs are errors-only because they share stdout |
| Stdio | `peakbot --stdio` | Exactly one session | NDJSON on stdin/stdout; stdout is protocol-only |
| Desktop | Tauri app | Web UI in a system webview + a supervised sidecar server | `desktop.md` |
| Mobile | Tauri app | Web UI in a webview + in-process `LocalCore` | `mobile.md` |

The desktop and mobile shells never invent a second protocol: they load the same SPA against a real PeakBot web server.

---

## The shared controller seam

`UiAction` (`src/ui/ui_trait.rs`) is the inbound vocabulary every frontend dispatches through the loop in `src/main.rs`: send message, stop, switch model, change cwd, select `(profile, agent)`, pause/resume a sub-agent, kill session, shutdown, and the conversation verbs. Frontends emit these actions; they do not mutate agent state directly.

Outbound, every frontend receives the same `AppState` snapshots (serialized by `src/ui/wire.rs`). The web and stdio transports use the identical `OutboundMessage` enum; the TUI reads the state directly. Wire-only frames (`ready`, `attached`, `models_available`, `conversations_list`, `recent_dirs`, `dir_listing`, `error`, `heartbeat`, `no_local_profile`) exist only on the duplex transports.

---

## Web router

`WebUi::router` (`src/ui/web/mod.rs:409`) merges the sub-routers below, then wraps everything except the CA download in the shared `require_token` layer when a token exists. Registration order matters: `/images/{id}` and the SPA fallback are registered before the token layer so they are gated; `/peakbot-ca.crt` is merged **after** the layer so it is tokenless.

| Method | Path | Module | Gate |
|---|---|---|---|
| GET | `/commands` | `mod.rs` | token |
| GET | `/images/{id}` | `images.rs` | token |
| GET | `/*` (SPA fallback) | `mod.rs` | token |
| GET | `/ws` (or 503 guard in needs_setup) | `mod.rs` | token |
| POST | `/api/system/install` | `system.rs` (host only) | token |
| GET/POST/DELETE | `/api/system/service` | `system.rs` (host only) | token |
| GET | `/api/setup` | `system.rs` | token; 404 tombstone |
| POST | `/api/setup/config` | `system.rs` | token; 404 tombstone |
| POST | `/api/setup/install` | `system.rs` | token; 404 tombstone |
| GET/POST/DELETE | `/api/setup/service` | `system.rs` | token; 404 tombstone |
| GET | `/api/settings` | `settings.rs` | token |
| GET/PUT | `/api/config` | `settings.rs` | token |
| POST | `/api/config/validate` | `settings.rs` | token |
| GET | `/api/pairing` | `settings.rs` | token |
| ANY | `/api/{*rest}` (unknown API) | `settings.rs` | token; 404 JSON |
| POST | `/api/uploads` | `uploads.rs` | token |
| GET | `/api/uploads/{convo}/{id}` | `uploads.rs` | token |
| GET | `/api/conversations` | `conversations.rs` | token |
| POST | `/api/conversations/{convo}/kill` | `conversations.rs` | token |
| GET | `/api/notify/stream` (SSE) | `notify.rs` | token; absent when notifications off |
| GET | `/api/cloud/{state,devices,devices/{id}/profiles,events}` | `cloud_api.rs` | token |
| POST | `/api/cloud/{login,genesis,enroll/approve,enroll/reject,enroll/retry,devices/{id}/revoke,logout}` | `cloud_api.rs` | token + settings-tab gate |
| ANY | `/r`, `/r/`, `/r/{*rest}` | `remote/proxy.rs` | token; three allowlisted shapes |
| GET | `/peakbot-ca.crt` | `mod.rs` | **tokenless** (TLS only) |

System routes exist only in the `host` edition. `needs_setup` mode swaps `/ws` for a 503 guard and serves the SPA + settings so first-run can run; conversation, notify and cloud routes are absent. The `/api/setup*` routes are 404 tombstones (moved to `/api/system/*`).

---

## WebSocket and delta protocol

- **Attach:** the URL carries `?convo=<uuid>`; the first inbound frame is `{"type":"attach","convo":…,"profile"?,"agent"?,"relayed"?,"since"?}`. The reply is `attached {convo}` carrying the real id (which may differ on a resume→fresh fallback), so the client rewrites the URL.
- **Version:** `ready` carries `v`; `PROTOCOL_VERSION = 1` (`src/ui/wire.rs:51`). A build without `v` reads as 0.
- **Liveness:** the server sends an app-level `heartbeat` text frame every 20 s (`HEARTBEAT_INTERVAL`), plus a 30 s WebSocket ping; the writer times out at 120 s. The SPA arms its watchdog only on `heartbeat`.
- **Reconnect:** the SPA re-dials with capped exponential backoff starting at 500 ms, doubling to an 8 s cap; the same `convo` is re-sent, so a reconnect rejoins the same live session. `connected` tracks the **attach** (`attached` frame), never the socket open; the ladder resets only on a healthy attach (one surviving `HEALTHY_DWELL_MS` = 2 s) or an explicit restart — a remote that opens, errors and closes without attaching keeps the ladder growing instead of storming.
- **Delta frames:** a `state` frame may carry `messages_from: n`, meaning `state.chat.messages` holds only the authoritative suffix from index `n`. The cursor is `{n, timestamp, epoch}`: `n` is a prefix length ≥1, `timestamp` is the exact raw wire string of message `n-1` (never parsed), and `epoch` is `history_epoch` (a JS-safe u53). The server validates `n` in range, `epoch`, and the timestamp at `n-1`; invalid lineage or a cold miss falls back to full frames — no protocol bump.
- **Rebase:** after 10 newly applied authoritative rows the client sends `sync_anchor` (alias `rebase`) with the same cursor; the server validates and moves the socket base. A malformed cursor never fails a frame; it forces full frames for that socket.
- Coalescing is safe because delta frames are absolute against their socket anchor, never chained or acked.

The turn-end feed is `GET /api/notify/stream`: one `data:` JSON frame (`{"type":"turn_end",…}`) per finished turn in any conversation this server owns, plus a `:` keepalive every 15 s. It never attaches or creates a session. The owning contract is in `runtime.md`/`state.md`; relayed conversations are covered in `remote.md` (OI-04).

---

## SPA map (`web/src/`)

| File | Role |
|---|---|
| `state.ts` | Wire mirror of the Rust `AppState`/frame types |
| `adapt.ts` | Rust wire → view-model adaptation |
| `useAgent.ts` | Socket lifecycle, attach/reconnect, delta handling, heartbeat watchdog |
| `deltaSync.ts` | Cursor construction, rebase cadence (`ANCHOR_EVERY = 10`) |
| `conversationCache.ts` / `conversationMerge.ts` | Shared IndexedDB cache and origin merge (`remote.md`) |
| `useConvoTabs.ts`, `useMobileChats.ts` | Desktop tabs / phone chat list |
| `Boot.tsx` | First-run dispatch: `cloud_only` → CloudFirst, `needs_setup` → FirstRun, else app |
| `settings/` | Settings panes (`Settings.tsx`, `providers`, `mcp`, `profiles`, `general`, `system`, `raw`) |
| `cloud/` | Cloud-first onboarding, CloudPane, SAS words, trust banner (`cloud.md`) |
| `components/` | Chat transcript, composer, panels, phone `PanelsSheet` |

Settings is reached via ⚙ / Ctrl+, / ⌘+,: panes Providers & Models · MCP servers · Profiles (profile → agent) · General · System · Raw YAML, with a Global / This-repo scope switch (repo scope edits only `profiles:`). The server validates every save with the same `Config::parse` as boot and computes `restart_required` server-side (`boot_only_diff`); the client keeps no list. The gear is hidden when the active profile's `ui.tabs` filters out `settings` (and cloud mutating routes then return 403 `settings_disabled`); the whole settings API is refused under a `--profile` pin.

**First run:** with no global config the chat is replaced by the guided setup (Welcome → Provider → Agent → Web → Review → Finish) that writes the config; `/setup` is the same screen. A settings-probe failure (404/403/network) never blocks the chat. A cloud-only config (`cloud_only: true`) mounts `CloudFirst` regardless of `needs_setup` (`cloud.md`).

**Phone layout:** below 1024 px the chat is full width and the side panels open as a bottom sheet from a header button; the phone app's Chats screen has a machine selector when remote servers exist.

---

## TUI and stdio

- **TUI** (`src/ui/repl/`): ratatui, one session. `RUST_LOG` is errors-only because logs share stdout; `Ctrl+P` toggles pause/resume; `[img:/path]` and `[img:https://…]` copy an image into the session store; slash commands and popup completion use `builtin_commands()`.
- **Stdio** (`src/ui/stdio/mod.rs`): NDJSON; one stdout line = one outbound frame, and nothing except protocol frames is written to stdout. It is single-session — no sticky registry, so `active`/`running` flags are always false. It speaks the identical `OutboundMessage`/`InboundMessage` types as the web socket.

---

## Slash commands

`builtin_commands()` (`src/ui/ui_trait.rs:143`) is the single source of truth for the popup, `/help`, and the dispatcher. Exactly 21 commands, in this order:

`/help`, `/stats`, `/context`, `/compact`, `/conversations`, `/reset`, `/new`, `/save`, `/load <id>`, `/delete <id>`, `/export <json|markdown>`, `/rename`, `/model [alias]`, `/profile [name]`, `/agent [name]`, `/cd [path]`, `/bg`, `/stop`, `/pause`, `/resume`, `/exit`.

`/load` and `/delete` address saved conversations by **1-based index or UUID** (the picker feeds the id back). `/profile` and `/agent` take the **rest of the line** as the name (spaces work), are case-sensitive, and lock after the first turn. `/model <alias>` starts a **new conversation** on that model; `/new` keeps the current selection and rebuilds on the currently-active model. Slash commands sent through `send_message` are classified server-side.

`builtin_commands()` is authoritative. Prose copies of this list elsewhere (including the root contributor doc) can drift — verify against the function, not the table.

---

## Known Behaviour / Constraints

- The web server and TUI/stdio are mutually exclusive at startup (one `Ui` per process).
- `/ws` is 503 in `needs_setup` mode; the SPA reads `GET /api/settings` first and never opens the socket then.
- `/api/{*rest}` is a JSON 404, so unknown API paths never fall through to the SPA `index.html`.
- Delta state frames are per-socket absolute suffixes; the protocol never chains or acks frames.
- `?convo=` is the sticky identity; a conversation can have multiple sockets (tabs) and survives a disconnect.
- Remote-profile sockets are **relayed**, not paired with a local session; the proxy allowlist is exactly three shapes (`remote.md`).
- `--profile` pins a global profile: `/profile` is refused, repo files are ignored, and the settings API is disabled.
- TUI/stdio refuse remote profiles outright (there is no web server to relay through); a relay-only config refuses the whole run.

---

## Reference Docs

- `src/ui/wire.rs:51` — `PROTOCOL_VERSION = 1`; inbound/outbound frame enums
- `src/ui/ui_trait.rs:143` — `builtin_commands()` (21 entries)
- `src/ui/delta.rs` — `AttachCursor`, `validate_cursor`, `REBASE_EVERY = 10`
- `src/ui/web/mod.rs:409` — `WebUi::router` route table and token-layer ordering
- `src/ui/web/mod.rs:664` — `TOKEN_COOKIE` (`security.md` owns the auth contract)
- `src/ui/web/settings.rs:866` — settings/config/pairing routes; `cloud_only`/`edition`
- `src/ui/web/system.rs:565` — `/api/system/*` and the `/api/setup*` tombstones
- `src/ui/web/uploads.rs:241` — upload routes
- `src/ui/web/conversations.rs:22` — conversation list/kill
- `src/ui/web/notify.rs:24` — turn-end SSE router
- `src/ui/web/cloud_api.rs:62` — cloud route table and gates
- `src/ui/web/remote/proxy.rs:39` — `/r/` proxy router
- `src/ui/stdio/mod.rs` — NDJSON transport
- `src/ui/repl/mod.rs` — TUI entry
- `web/src/Boot.tsx`, `web/src/useAgent.ts`, `web/src/deltaSync.ts`, `web/src/state.ts`, `web/src/adapt.ts` — SPA contract
- `Makefile` (`web`, `dev`) — SPA bundle and HMR loop

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — surfaces, route table, WS/delta protocol, SPA map, settings/first-run, TUI/stdio, 21 slash commands.
