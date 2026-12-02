# Remote Profiles and the Remote Cache

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/config/remote.rs`, `src/ui/web/remote/`, `src/ui/web/conversations.rs`, `web/src/conversationCache.ts`, `web/src/conversationMerge.ts`

---

## Summary

A remote profile points one PeakBot at another PeakBot server. The remote owns the conversation, session, persistence and reaper; the local server only relays frames over one WebSocket and never answers with a local agent. The SPA merges local and remote conversation rows and caches opened content in one IndexedDB database. This file owns the remote config contract, the `/r/` proxy, protocol-version matching, token/CA handling for remotes, and the remote/cloud SPA cache/delta rules. Generic WS protocol is in `frontends.md`; the trust model is in `security.md`.

---

## Configuration

```yaml
profiles:
  home-dev:
    remote:
      url: https://203.0.113.10:7823   # scheme://host[:port] only
      token: …                        # the REMOTE's web token
      ca: sha256:<64 hex>             # or `ca: system`
      profile: dev                    # REQUIRED: profile on the remote
      agent: team                     # optional
    ui: { color: purple }             # the only local key allowed
```

Validation (in `Config::parse`, via `parse_remote`):

- **Global-only:** a `remote:` definition in a repo `.peakbot/config.yaml` is an error; a repo profile cannot shadow a global remote.
- **Only `remote` + `ui.color`:** `agents`/`tools`/`mcps`/`fetch_url`/`env`/`memory`/`vector_db`/`ui.tabs` are errors on a remote entry.
- **URL:** `https://`, or plain `http://` **only** for `127.0.0.0/8`, `::1`, or `localhost`. No path, query, fragment, or userinfo — the token goes in `token`.
- **CA:** required for https (`sha256:<64 lower hex>` or `system`); forbidden on loopback http. There is no "https with default trust" state.
- **Token:** non-empty and cookie-safe (no whitespace, controls, `;`, `,`, `"`) — it travels as a cookie value.
- **Names:** `profile` and optional `agent` follow the usual name rule; `.` and `..` are refused.
- **Uniqueness:** the same `(origin, profile)` pair may not be declared twice.
- **Repos:** repo profiles are listed first; a global profile and a remote share the ordered `profiles:` map.

---

## What a remote owns

- The remote server persists and serves the conversation; the local server creates no session and holds no history for it.
- Frames are relayed: the local server opens one WebSocket to the remote and pumps both directions. The SPA sees one tab, no webview navigation.
- **A local agent never answers a remote conversation.** If the remote is down, the relay gives a clear bounded error (E-DOWN) rather than falling back locally.
- The merged conversation list is local rows plus each remote's rows (fetched over token-gated `GET /api/conversations`, ≤2 s per remote; a down remote contributes none), tagged with the local profile name. Killing a remote row is routed to its server.

---

## `/r/` proxy (`src/ui/web/remote/proxy.rs`)

Exactly three allowlisted shapes; everything else under `/r/` is a local 404, so the SPA fallback never answers and the remote is never contacted for a non-allowlisted path:

| Shape | Maps to |
|---|---|
| `GET /r/{profile}/<typed target>` | upstream `GET <target.path()>`; the tail is parsed to a typed target before any network |
| `POST /r/{profile}/api/uploads?convo=&name=` | upstream upload; the query is rebuilt from parsed parts only |
| `ANY /r`, `/r/` (empty tail) | 404 |

- The upstream request carries only the remote's token cookie (plus the browser's Content-Type on upload); the browser's query string — including any `token=…` — never reaches the remote.
- Response headers come from a four-entry allowlist (`Content-Type`, `Content-Length`, `Cache-Control`, `Content-Disposition`); **never** `Set-Cookie`, CSP, or ACAO.
- Both directions stream; the proxy adds no body limit of its own (a 30 MiB upload must pass). A remote `Content-Length` is preserved as length framing.
- `{profile}` resolves through the core's `Directory`: a remote name, or `profile@device` through the verified cloud chain. `.`/`..` can never be a profile.
- Uploads and images stream through these routes; every root-relative image URL in remote state is re-rooted under `/r/<profile>/` so nothing auto-loads a local endpoint.
- Failure mapping: 401 → 502 E-AUTH (a 401 at the local origin would read as a local auth failure), unreachable → 502 E-DOWN, timeout → 504, payload too large → 413.

---

## Protocol and error codes

`PROTOCOL_VERSION = 1` must match **exactly** on both sides; the local and remote `ready.v` values are compared. Error codes:

| Code | Meaning |
|---|---|
| `E-VERSION` | Protocol versions differ; the message names both versions |
| `E-CHAIN` | A relayed socket tried to open another remote profile (chaining blocked) |
| `E-AUTH` | The remote rejected the token (401) |
| `E-TLS-PIN` | The fetched CA fingerprint did not match the configured `ca`; names both fingerprints |
| `E-DOWN` | The remote is unreachable |

Chaining is structurally impossible: a relay re-attaches with `relayed: true`, and a remote-profile target is refused. TUI and stdio cannot relay at all, so they refuse remote profiles with a clear message (and refuse a wholly relay-only config — `cloud.md`).

---

## Tokens, CA pinning, pairing

- `RemoteToken` is Debug/Display-redacted (`RemoteToken(***)`); only the remote `Client` reads the raw value to build the `peakbot_token` cookie. The remote token never appears in a URL.
- **The local web token never leaves the local server:** every request to a remote is built from the `RemoteProfile` alone.
- CA pinning: the remote's public CA is fetched once (tokenless), its fingerprint checked against `ca`; a mismatch is a hard E-TLS-PIN, and after that only that CA is a root. `ca: system` is an explicit opt-in; there is **no** fallback to system roots or plaintext.
- Pairing: the TLS banner prints `🔑 CA fingerprint: sha256:…`; token-gated `GET /api/pairing` returns one link per phone-reachable host — `https://host:port/?token=…&ca=sha256:…` with the port included unless on 443, or `Unavailable{loopback_bind|no_tls}`. Settings → General → "Connect a phone or another PeakBot" lists the links (host labels only; the token URL appears behind Show QR) with a profile dropdown appended client-side.
- Settings → Profiles → "+ Add remote profile" pastes such a link: the SPA splits it into `url`/`token`/`ca`/`profile` and creates `<profile> on <host>`. The split never judges — `Config::parse` is the validator.
- Remote changes are reload-safe on the **next attach / next list refresh**.

### Tab colour

`ui.color` (red, orange, yellow, green, teal, blue, purple, pink) colours the tab accent, picker row and chip dot for local and remote profiles. Unset → a stable `FNV-1a-32(name) % 8` over the palette. The server resolves it into `ProfileInfo.color`; the SPA never derives a colour.

---

## Shared remote/cloud SPA cache and delta

One IndexedDB database holds remote metadata, opened content, and roster/index data. Do not add native duplicate persistence, two-way sync, conflict resolution, localStorage conversation caches, or cache-as-second-source-of-truth behaviour.

- **Origin replacement:** a successful response replaces only that origin's data; offline/failed origins retain data. Cached/live rows merge into **one global 100-item recent set**, not 100 per device. Absence/offline is not deletion.
- **Bounds** (`web/src/conversationCache.ts`): 20 content entries, 24 MiB total, skip any entry over 8 MiB. Writes are settled-only.
- **Keying:** opened content is keyed by the stable origin/device id plus the conversation id; identical ids on different routes stay isolated. A rename may cold-miss/orphan but must not purge.
- **Cursor:** `{n, exact raw timestamp string, history_epoch}` — `n` is the cached prefix length; `epoch` is the durable JS-safe `history_epoch`. The server validates `n`, the timestamp at `n-1`, and the epoch; a valid frame carries current metadata plus the absolute suffix `messages[n..]` against the same frozen attach-time prefix.
- **Rebase:** after **10** newly applied authoritative rows the client may send `sync_anchor`/`rebase` with the same cursor; the server validates and updates the socket base. Rebase is socket/in-memory state and does not force an IndexedDB write.
- **Cold miss / invalid lineage** falls back to full frames without a protocol/PIPE bump. Frames are never chained or acked and are coalescing-safe.
- **Purge rules:** offline/stale/fetch failure/rename/non-revoke trust errors retain caches. Trusted-roster removal or a revoked device purges only that device; self-revoke/logout purges that cloud account's cloud caches. Never prune by presence.
- **List refresh** occurs only on list-surface open, foreground/reconnect while visible, manual refresh, or turn end while visible. Chat open/switch/resume/reattach/cold boot into chat causes no list request.
- Replay quiesces runtime/liveness fields, is visibly labelled, and offers manual refresh; a late IndexedDB read must not overwrite live state or a newly selected conversation.

The delta/WS mechanics are shared with `frontends.md`; the cache is additive and never authoritative over a live socket.

---

## Known Behaviour / Constraints

- A remote conversation's kill is routed to the remote server; a kill while a turn runs is refused (Stop first).
- The merged list attaches `profile` and `machine` metadata; the SPA uses it for per-origin cache snapshots.
- Remote token handling is cookie-only; the local token is never forwarded.
- `ca: system` is the only public-trust opt-in; there is no opportunistic fallback.
- Remote profiles in the TUI/stdio are refused before a socket is opened.
- Cloud peers are addressed as `profile@device` through the verified chain; device labels are view-only.

---

## Open Questions

- ❓ **OI-04 — Relayed remote/cloud turn-end events do not reach the local desktop notifier** — the remote owns the turn-end event; the local notifier listens only to its own feed → `project/open-issues.md#oi-04`

---

## Reference Docs

- `src/config/remote.rs` — `RemoteProfile`, `Endpoint`, `Trust`, `parse_remote`, `parse_endpoint`
- `src/config/file.rs:119` — `RemoteDef`, `RemoteUi` (`ui.color` only)
- `src/config/resolve.rs:3068` — duplicate `(origin, profile)` rejection; repo-remote rejection
- `src/ui/web/remote/mod.rs` — `Client`, `Directory`, E-AUTH/E-TLS-PIN
- `src/ui/web/remote/relay.rs:297` — exact `PROTOCOL_VERSION` check and E-VERSION
- `src/ui/web/remote/proxy.rs:39` — the three allowlisted `/r/` shapes, header allowlist
- `src/ui/web/conversations.rs` — merged list and kill routing
- `src/ui/wire.rs:265` — `ConversationSummaryWire` (`profile`, `machine`)
- `src/ui/delta.rs` — cursor schema and `REBASE_EVERY = 10`
- `web/src/conversationCache.ts:20` — 20 entries / 24 MiB / 8 MiB bounds
- `web/src/conversationMerge.ts:17` — global 100-item recent set
- `web/src/useAgent.ts`, `web/src/deltaSync.ts` — attach/cursor/rebase client
- `src/ui/web/settings.rs:142` — `pairing_links`, `PairingWire::Unavailable`
- `tests/settings_remote_profile_tests.rs`, `src/ui/web/remote/client_tests.rs`, `src/ui/web/remote/relay_tests.rs`, `tests/mobile_relay_phase_a.rs` — remote/cache tests

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — config validation, remote ownership, `/r/` proxy, protocol/error codes, token/CA/pairing, tab colour, SPA cache/delta contract.
