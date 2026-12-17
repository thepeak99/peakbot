# Cloud Mode — Client, Actor, Enrollment

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/cloud/`, `src/boot.rs`, `src/embed.rs`, `src/ui/web/cloud_api.rs`, `web/src/cloud/`

---

## Summary

Cloud Mode joins this PeakBot to a relay account so its devices can pair and forward conversations. It is enabled by a `general.cloud` block (`relay` + `ca`, plus the opt-in `push` flag), absent means off, and the change is restart-only. The client is one `CloudLink` actor that owns the relay socket, the verified device chain, and every peer session; the web API and SPA talk to it through `CloudHandle`. This file owns the client side — config, cloud-first boot, secrets, enrollment, the `/api/cloud/*` surface, and transport policy. The wire protocol and relay server are in `cloud-relay.md`; the trust model is in `security.md`.

---

## Configuration and boot

```yaml
general:
  cloud:
    relay: https://relay.example.com
    ca: system            # or sha256:<64 lower hex>
    push: true            # opt-in turn-end push forwarder (default false)
```

- `CloudDef` uses `deny_unknown_fields`; there is no `enabled: false` — delete the block to disable (`src/cloud/config.rs`).
- `relay` + `ca` reuse the remote-profile `parse_endpoint` rules exactly (https + explicit trust, or loopback plaintext). Errors are keyed `general.cloud.relay` / `general.cloud.ca`.
- `push: true` (default false) is the explicit per-server opt-in for the turn-end push forwarder: `boot::spawn_push_forwarder` spawns the ONE detached sequential consumer (`src/cloud/push_forwarder.rs`) that sends one bounded, empty-body `POST /push/notify` per real turn end (`CloudHandle::push_notify` — Bearer session token, Active-only gate, 5 s whole-send timeout, any 2xx, no retry). It is independent of the local `general.notifications` SSE feed: the turn-end channel is ALWAYS built at boot, and the feed's 404 gate is the config, not the channel. Off ⇒ zero turn-timing requests (privacy + bandwidth); request failures are best-effort (warn, never delay/fail a turn). Boot-only — no Settings UI, no reload path.
- `boot_cloud` spawns the process-wide actor when the block exists and publishes it via `cloud::set_boot_handle`; absent ⇒ the web API answers `404 {"error":"cloud_disabled"}` (`src/boot.rs:277`).
- `general.cloud` is **restart-only** (`config.md` reload table).

### Cloud-first boot

`CLOUD_FIRST_CONFIG` is exactly these 67 bytes (`src/boot.rs:24`):

```
general:
  cloud:
    relay: https://cloud.shifu.sh
    ca: system
```

`load_config_cloud_first` writes it when the global config is `Missing` **and** `cloud_first_allowed(web_mode, pinned, repo_config_exists)` — web mode, not `--profile`-pinned, no repo config. It is create-only via `O_CREAT|O_EXCL` (`create_new`), mode `0600`, `sync_all`; an existing file wins. Any create/reload failure returns the original `Missing`, so the existing `needs_setup` path remains the fallback. A zero-profile config is legal **iff** `general.cloud` is set (controller mode); `web_boot` treats it as Ready with no models and an empty alias.

The SPA reads `cloud_only` from `GET /api/settings` (true exactly when `general.cloud` is set and `catalog.home()` is `None`) and mounts `CloudFirst` regardless of `needs_setup`. After login reaches Active it hands off once: desktop → an in-app restart; Local mobile → land-on-Chats marker + restart; browser → honest manual-restart copy.

The TUI and stdio cannot relay, so a relay-only config refuses the whole run with the locked message in `RELAY_ONLY_REFUSAL` (`src/main.rs:223`): every profile is a remote profile — use the web UI.

---

## The actor

- Exactly one `CloudLink` actor (`src/cloud/actor.rs`) owns the socket, the verified chain, and the `HashMap<DeviceId, Session>` of peer sessions. There is no mutex around protocol state.
- Callers use `CloudHandle`: commands in (`login`, `genesis`, `approve`, `reject`, `retry_enroll`, `revoke`, `logout`, `open`, `profiles`, `suspend`, `resume`, `stop`), `watch<CloudState>` out.
- Published states (`CloudStateKind`): `Disabled`, `LoggedOut{reason}`, `Connecting{attempt,last_error}`, `Pending{empty_account,sas,rejected}`, `Active{devices,requests}`, `Trust(error)`. Invariant: no peer sessions exist unless `Active`.
- Connect sequence per socket: token → `GET /ws` → pre-Hello chain fetch → pin/`chain::sync` (failure ⇒ `Trust`, no Hello) → `Challenge` → signed `Hello`/`HelloPending` → `Welcome` → run loop.
- The card's platform byte is `1` for the host edition and `4` for the Local phone edition (`src/boot.rs`); the device identity is derived only from the seed.

---

## Secrets

- `SeedStore` (`src/cloud/keyring.rs`): OS keyring on hosts (service `peakbot`, accounts keyed by relay origin), a `0600` JSON file fallback (`<state>/secrets.json`) when the keyring is unavailable, and `MemSeedStore` in tests. The choice is probed **once** at boot so the two never split-brain.
- The file fallback refuses to read a file looser than `0600` (error names `chmod 600`), and `wipe` removes it.
- `Seed` and `SessionToken` are `!Clone` and Debug-redacted; secret bytes never reach a log or an error string.
- The phone uses the Android Keystore / iOS Keychain instead (`mobile.md`): service `sh.shifu.mobile`, accounts `cloud-seed` / `cloud-token`, seed base64 → 64 bytes, only "not found" is `None`.

---

## Enrollment

1. **Genesis:** the first device on an empty account appends the genesis entry and becomes the pinned trust anchor.
2. **Joining:** a new device freezes the current chain head *before* showing the SAS, then posts one signed + sealed `EnrollRequest` to every active device (`post_enroll_request`).
3. **SAS:** six BIP-39 words from `sha3_256(...)` over the card and frozen head (`crates/cloud/src/sas.rs`); the human compares them out of band.
4. **Approval:** any active device approves with an explicit `letter_id` — nothing is ever approved implicitly; approve appends the new card and resolves on the sync that contains it.
5. **Pending / reject:** a pending device stays `Pending` (SAS shown once the request is posted); an active device's reject clears the SAS and blocks auto-retry until `retry_enroll` or a fresh login.
6. **Revoke:** any active device can revoke another; a revoked device's sessions close with `REVOKED`, and a self-revoke on the chain is terminal (`Trust`).
7. **Logout:** best-effort self-revoke only when other active devices remain → `POST /logout` → wipe the seed, token, pin, and chain cache → `LoggedOut{SignedOut}`. Steps 2–3 always run.
8. **Trust:** a pin mismatch, diverged history, or revoked self surfaces as `Trust`; the SPA shows a trust banner and never continues.

---

## Cloud API (`/api/cloud/*`)

Merged inside the token layer in both editions. With no handle every route is `404 cloud_disabled`. All bodies JSON; errors `{"error":code,"message":…}`.

| Method | Path | Notes |
|---|---|---|
| GET | `/api/cloud/state` | Current `CloudState` DTO |
| GET | `/api/cloud/devices` | Active devices |
| GET | `/api/cloud/devices/{id}/profiles` | Profiles on a device |
| GET | `/api/cloud/events` | SSE: full state on connect + per change + 15 s keepalive |
| POST | `/api/cloud/login` | OIDC sign-in |
| POST | `/api/cloud/genesis` | First device |
| POST | `/api/cloud/enroll/approve` | Requires explicit `letter_id` |
| POST | `/api/cloud/enroll/reject` | Requires `letter_id` |
| POST | `/api/cloud/enroll/retry` | Clears a rejected attempt |
| POST | `/api/cloud/devices/{id}/revoke` | 64-hex device id |
| POST | `/api/cloud/logout` | Self-revoke (best effort) + wipe |

The mutating routes (`login`, `genesis`, `enroll/approve`, `enroll/reject`, `enroll/retry`, `devices/{id}/revoke`, `logout`) run behind a settings-tab gate: `403 {"error":"settings_disabled"}` when the active profile filters out `settings`. Read routes stay available. Error mapping: `NotActive`→409 `not_active`, `Trust`→409 `trust`, `Offline`→504 `offline`, `UnknownDevice`→404, `Io`/`Reset`→502 `relay`/`refused`, bad device id→400 `bad_device_id`.

---

## Transport

- `src/cloud/relay_http.rs` is the shared HTTPS policy: `Endpoint` trust, a success-only TLS cache, and fingerprint-verified CA bootstrap. Token redemption, logout, and `/ws` all use it — **never** a bare `reqwest::Client::new()` (it caused Android verifier panics and desktop pinned-CA failures).
- WebSocket dial: `wss` when TLS is configured, `Authorization: Bearer <token>`; a 401 deletes the token and moves to `LoggedOut{Expired}`.
- The relay token travels as a bearer/cookie credential to the relay only; no server token is written into a URL (`security.md`).

---

## Protocol summary (client view)

- `cloud::PROTOCOL_VERSION = 1` — exact match in `ready.v`; `PIPE_VERSION = 3` — duplex, role-namespaced streams.
- Letters: TTL 900 s, skew 300 s, seen retention 1200 s, max 8192 B, 8 pending per recipient, 4 pending devices per account; QR secret 900 s.
- Handshake: hello/handshake 30 s; chain cap 65 536 entries, 256 per batch.
- Framing: 1 MiB inner, 64 KiB chunk, 64 MiB logical message, 256 KiB one-shot.
- Flow control: 512 KiB credit with 256 KiB grants, 60 s send stall / 120 s receive stall, 64 streams, session lifetime 86 400 s.
- All linked devices must run the same pipe v3 (OI-05 covers the mixed-version failure path). Full constants and the relay contract: `cloud-relay.md`.

---

## Known Behaviour / Constraints

- Cloud Mode is controller-only on the phone (`inbound = None`): it may open outbound sessions but refuses inbound ones.
- Route key `profile@slug` is load-bearing for selection, storage, URLs, and `/r/` paths (`src/ui/web/remote/listing.rs`); device labels are view-only and colours can collide.
- The first device is a permanent trust anchor, not an ongoing primary: any active device may approve or revoke.
- CloudPane dialogs close in `finally`; failures surface in pane status rather than leaving a modal open.
- No presence contract: a device's `online` is `None` until a pipe answers.

---

## Open Questions

- ❓ **OI-04 — Relayed remote/cloud turn-end events do not reach the local desktop notifier** — the remote server owns the turn-end event; the local notifier only listens to its own `/api/notify/stream` → `project/open-issues.md#oi-04`

---

## Reference Docs

- `src/boot.rs:24` — `CLOUD_FIRST_CONFIG`; `cloud_first_allowed`; `boot_cloud`
- `src/cloud/config.rs` — `CloudDef`, `parse_cloud`, `origin_slug`
- `src/cloud/actor.rs` — one-actor connect sequence, enrollment, logout, sessions
- `src/cloud/link.rs:46` — `CloudStateKind` / `CloudState`
- `src/cloud/keyring.rs` — `SeedStore`, keyring/file fallback, `0600` refusal
- `src/cloud/store.rs` — `Seed`/`SessionToken` (`!Clone`, redacted)
- `src/ui/web/cloud_api.rs:62` — route table, `cloud_disabled`, settings gate, SSE
- `src/main.rs:223` — `RELAY_ONLY_REFUSAL`
- `src/embed.rs` — Local core cloud attach (controller-only)
- `crates/cloud/src/constants.rs` — protocol constants
- `crates/cloud/src/sas.rs` — six-word SAS
- `web/src/cloud/CloudFirst.tsx`, `web/src/Boot.tsx`, `web/src/cloud/CloudPane.tsx` — SPA handoff and panes
- `tests/cloud_first_run.rs`, `tests/cloud_config_tests.rs`, `tests/cloud_api_tests.rs` — cloud-first and client tests

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — config, cloud-first boot, actor, secrets, enrollment, cloud API, transport, protocol summary.
