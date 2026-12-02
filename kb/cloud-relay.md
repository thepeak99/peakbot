# Cloud Relay — Protocol and Server

**last_updated:** 2026-12-01
**confidence:** verified (protocol/server code)
**source_of_truth:** `crates/cloud/src/`, `crates/relay/src/`, `crates/relay/examples/dev_relay.rs`

---

## Summary

Cloud Mode runs over a relay: a server that authenticates devices through OIDC, keeps an opaque device chain and sealed enrollment letters in SQLite, and forwards encrypted Pipe traffic without understanding it. `crates/cloud` is the pure protocol crate (no I/O; rng and time are passed in); `crates/relay` is the server. The client actor is in `cloud.md`. This file owns the wire contract, the relay's routes/OIDC/store/privacy/limits, and the deployment gap. The `Cargo.toml` comment calling the relay a "SKELETON" is stale — Pass A and Pass B are implemented and tested.

---

## Crate roles

| Crate | Responsibility | Key modules |
|---|---|---|
| `crates/cloud` | Pure protocol: framing, handshake, chain, letters, SAS, codec, constants; no I/O | `constants`, `frames`, `framing`, `handshake`, `chain`, `letter`, `sas`, `card`, `codec`, `bip39`, `b64`, `ce`, `link`, `domain`, `error` |
| `crates/relay` | Server: OIDC, WebSocket auth, SQLite chain/letters, opaque Pipe forwarding | `http`, `oidc`, `hub`, `conn`, `store`, `limits`, `config`, `main` |

`crates/cloud`'s tests include `chain`, `codec`, `frames`, `framing`, `handshake`, `letters`, `link`, `sas`, and `vectors`.

---

## Constants (`crates/cloud/src/constants.rs`)

| Constant | Value | Meaning |
|---|---|---|
| `PROTOCOL_VERSION` | `1` | Envelope protocol (protocol version 1); exact match, no negotiation |
| `PIPE_VERSION` | `3` | Duplex, role-namespaced streams; exact match, no fallback |
| `TTL_LETTER` | 900 s | Sealed-letter lifetime |
| `SKEW` | 300 s | Clock-skew allowance |
| `SEEN_RETENTION` | 1200 s | Replay-set retention (TTL + skew) |
| `MAX_LETTER` | 8192 B | Max sealed letter |
| `MAX_PENDING_LETTERS` | 8 | Pending letters per recipient |
| `MAX_PENDING_DEVICES` | 4 | Pending devices per account |
| `QR_SECRET_TTL` | 900 s | Single-use QR/link secret |
| `HELLO_WINDOW` | 30 s | Hello after Challenge |
| `HANDSHAKE_TIMEOUT` | 30 s | Pipe handshake timer |
| `MAX_CHAIN_ENTRIES` | 65 536 | Chain cap |
| `MAX_CHAIN_BATCH` | 256 | Entries per `Chain` message |
| `MAX_INNER` | 1 048 576 B | bincode limit for inner plaintext |
| `MAX_CHUNK` | 65 536 B | Stream chunk |
| `MAX_LOGICAL_MESSAGE` | 64 MiB | Largest logical message / per-session reassembly budget |
| `FRAME_ONESHOT_MAX` | 256 KiB | Rides in one `StreamMsg::Frame` |
| `CREDIT_INITIAL` / `CREDIT_MAX` | 512 KiB | Per-direction receive window |
| `CREDIT_GRANT` | 256 KiB | Credit returned per this many consumed bytes |
| `CREDIT_STALL_SECS` | 60 s | Sender wait for credit |
| `RECV_STALL_SECS` | 120 s | Receiver wait for the next record |
| `MAX_STREAMS` | 64 | Concurrent streams |
| `MAX_RECORDS` | 2^32 | Per-direction record cap |
| `SESSION_LIFETIME` | 86 400 s | Pipe session lifetime |
| `MAX_ENVELOPE_PIPE` | `MAX_INNER + 4096` | Pipe envelope decode limit |
| `MAX_ENVELOPE_CHAIN` | `6671 * MAX_CHAIN_BATCH + 4096` | Chain envelope decode limit |

**Close reasons** (informational; never used for decisions): `0` normal, `1` protocol, `2` sequence, `3` decryption error, `4` limit, `5` revoked, `6` trust, `7` unknown version, `8` replaced, `9` timeout, `10` misrouted.

**Stream reset codes:** `1` unsupported, `2` not found, `3` too large, `4` internal, `5` cancelled, `6` protocol.

**Relay error codes:** `1` unsupported version, `2` unauthorized, `3` bad hello, `4` not permitted, `5` conflict, `6` invalid entry, `7` mailbox full, `8` too many pending, `9` too large, `10` rate limited.

---

## Layers

1. **SAS** — six-word out-of-band check (BIP-39) over the card and frozen chain head.
2. **QR/link** — single-use secret, 900 s TTL, for enrollment.
3. **Letters** — signed + sealed enrollment letters (≤8 KiB), ≤8 pending per recipient, ≤4 pending devices per account.
4. **Chain** — append-only device history (≤65 536 entries) the relay stores as opaque bytes and serves in ≤256-entry batches.
5. **Handshake** — SIGMA-style `Hs1`/`Hs2`/`Hs3`; `Hello` within 30 s of `Challenge`; 30 s handshake timer.
6. **Transport v2 framing** — `FrameBegin` / `Chunk` ≤64 KiB / `FrameEnd`; messages ≤256 KiB ride in one `StreamMsg::Frame`; per-stream credit; disjoint role-namespaced stream IDs.
7. **Pipe v3** — duplex sessions; either side may open streams; `inbound=None` refuses at once; `Unreachable` tears down.

All linked devices must run the same pipe v3 (0.30.0 release notes); no relay or data migration is required. The exact mixed-version close path is **OI-05**. The actor does answer a foreign version byte with `Close{UNKNOWN_VERSION}` on the sender's own session id so it fails fast, but the full user-visible sequence is untraced.

---

## Relay routes (`crates/relay/src/http.rs:129`)

| Method | Path | Purpose |
|---|---|---|
| GET | `/login` | OIDC authorize kickoff (`?issuer=<name>&redirect_uri=…&code_challenge=…&state=…`) |
| GET | `/oidc/callback` | Code exchange; derived `redirect_uri = {origin}/oidc/callback` |
| POST | `/token` | One-time code + PKCE verifier → session token |
| POST | `/logout` | Drop the account's session(s) |
| GET | `/ws` | Device WebSocket upgrade (token + signed Hello) |

### OIDC

Hand-rolled confidential-client flow (`crates/relay/src/oidc.rs`): discovery + JWKS fetched **fresh per login** (no cache), JWS and registered claims via `jsonwebtoken 11` (aws-lc-rs), redirects not followed, 10 s per-request timeout. The configured issuer URL must equal the ID token `iss` byte-for-byte.

### `relay.yaml`

`deny_unknown_fields` (`crates/relay/src/config.rs`):

```yaml
bind: 127.0.0.1:8080           # plain HTTP; reverse proxy terminates TLS
public_url: https://relay.example.com   # bare origin; http only on loopback
db: relay.sqlite
issuers:                       # >= 1, unique names
  - name: idp
    url: https://idp.example.com
    client_id: peakbot
    client_secret_file: idp.secret
```

`public_url` rejects a path/query/fragment/userinfo and plain `http` off loopback. `app_scheme` must be reverse-DNS and not `http`/`https`. `ClientSecret` Debug is `<redacted>`; an empty secret file is an error.

### Store schema v1 (`crates/relay/src/store.rs`)

- `schema_version(version)`
- `accounts(id, issuer, subject, UNIQUE(issuer, subject))`
- `sessions(token_hash BLOB PK CHECK len=32, account_id, expires_at)` — **hash only**, never the token
- `chain_entries(account_id, seq >= 0, bytes BLOB, PK(account_id, seq))` — opaque chain
- `pending_devices(device_id BLOB PK len=32, account_id, card BLOB, expires_at)`
- `letters(id BLOB PK len=16, pending_id, active_id BLOB len=32, to_pending 0|1, sealed BLOB <=8192)`

One SQLite connection, one `std::sync::Mutex`, WAL + `locking_mode=EXCLUSIVE`.

### Privacy contract

`crates/relay/tests/privacy.rs` proves **nothing from Pipe ever reaches the SQLite files**: a random `PBMARK-<32 hex>` sent through a Pipe must not appear in any DB file, while the stored letter `sealed` bytes are the positive control. Tokens are stored as a 32-byte hash only. tungstenite/tokio-tungstenite logging is forced **off** because it logs whole frames at TRACE and would leak Pipe/letter bytes.

### Limits (`crates/relay/src/limits.rs`)

Session `SESSION_TTL` 14 days **idle**, sliding on each `/ws` upgrade; `FLOW_TTL` 600 s; `CODE_TTL` 60 s; `MAX_LOGINS_IN_FLIGHT` 1024 (→503); `OUTBOX_CAP` 32 (full ⇒ close 1013); `POSTS_PER_MINUTE` 30; `MAX_SOCKETS_PER_ACCOUNT` 32 (→429); `MAX_SOCKETS` 4096 global (→503 **before** handshake); sweeper 60 s; per-IdP 10 s.

### CLI

`peakbot-relay serve --config relay.yaml`; `peakbot-relay reset-account --config … --issuer … --subject …` (relay must be stopped; exit 0 ok, 1 no-such-account/DB error, 2 relay running).

### Dev harness

`crates/relay/examples/dev_relay.rs` — fake IdP auto-approves; plain HTTP on `:8080`/`:8099` by default; `--tls --host <ip> [--port 8443]` mints a self-signed CA in the cache dir and serves one HTTPS listener for relay routes + public `/idp/*` + tokenless `/peakbot-ca.crt`, while discovery/token/JWKS stay loopback HTTP. Test-only; never ships.

---

## Deployment status

- The production origin baked into `CLOUD_FIRST_CONFIG` is `https://cloud.shifu.sh` with `ca: system`.
- Release notes describe the production relay as **plain HTTP behind a TLS reverse proxy** (the relay does not serve TLS itself).
- **No deployment artifact is tracked**: no relay Dockerfile, unit, compose, or runbook is in the repo at this commit. `release.yml` never builds the relay.
- What is actually deployed (commit, `relay.yaml`, IdP configuration, database location) is unknown — **OI-01**.
- The dev relay previously ran at a LAN HTTPS endpoint; it is a test harness whose liveness must be rechecked before relying on it.

---

## Known Behaviour / Constraints

- The relay never decrypts Pipe: it routes peer-to-peer frames by device id; `inbound=None` and `Unreachable` are fast-fail paths in the client.
- Chain entries are opaque bytes; the relay validates length/shape, not device semantics.
- A letter's `sealed` blob is the only letter content stored; the plaintext never touches the DB.
- `reset-account` refuses while the relay is running (exit 2) to avoid a live DB mutation.
- `PROTOCOL_VERSION`/`PIPE_VERSION` are compile-time constants — there is no negotiated fallback.

---

## Open Questions

- ❓ **OI-01 — Production relay topology and deployment** — no tracked artifact proves what runs at `https://cloud.shifu.sh`, at which commit, with which `relay.yaml`/IdPs/DB → `project/open-issues.md#oi-01`
- ❓ **OI-05 — Pipe v3 mixed-version exact failure path** — 0.30.0 says update all devices together; the exact close/reason/user-visible sequence is not traced → `project/open-issues.md#oi-05`

---

## Reference Docs

- `crates/cloud/src/constants.rs` — every protocol constant, close/reset/relay codes
- `crates/cloud/src/framing.rs`, `crates/cloud/src/handshake.rs`, `crates/cloud/src/chain.rs`, `crates/cloud/src/letter.rs`, `crates/cloud/src/sas.rs` — protocol layers
- `crates/relay/src/http.rs:129` — relay routes
- `crates/relay/src/oidc.rs` — OIDC flow
- `crates/relay/src/config.rs` — `relay.yaml` shape/validation
- `crates/relay/src/store.rs:130` — schema v1
- `crates/relay/src/limits.rs` — relay limits
- `crates/relay/src/main.rs` — `serve` / `reset-account`
- `crates/relay/tests/privacy.rs` — no-Pipe-plaintext contract
- `crates/relay/examples/dev_relay.rs` — dev harness
- `crates/relay/Cargo.toml` — stale "SKELETON" comment (do not carry forward)
- `release-notes/0.29.0.md`, `release-notes/0.30.0.md` — deployment description and pipe v3 note
- `.gitea/workflows/ci.yml`, `.gitea/workflows/release.yml` — relay tests run; release does not build it
- `src/boot.rs:24` — production origin in `CLOUD_FIRST_CONFIG`

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — crate roles, constants, layers, routes, OIDC, config, store schema, privacy, limits, CLI, dev harness, deployment gap (OI-01, OI-05).
