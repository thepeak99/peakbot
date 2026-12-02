# MCP Servers

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/mcp_client.rs`, `src/mcp_auth.rs`, `src/config/mod.rs`, `src/tools/env.rs`

---

## Summary

MCP (Model Context Protocol) servers are process-wide subprocesses or HTTP connections started once at boot. Their tools are appended to every agent's tool set that the profile's `mcps:` filter allows. Servers are boot-only (a config edit that changes `mcps:` needs a restart). This file documents the transports, authentication (bearer and OAuth 2.1), token-cache discipline, per-profile filtering, and the sub-agent statefulness caveat.

---

## Config shape

```yaml
mcps:
  - name: filesystem                 # stdio subprocess (type omitted = stdio)
    command: "npx"
    args: ["-y", "@modelcontextprotocol/server-filesystem", "/path"]

  - name: my-bearer-mcp              # streamable-http + static bearer
    type: streamable-http
    url: https://example.com/mcp
    auth: { type: bearer, token: "…" }

  - name: linear                     # OAuth 2.1 + DCR + PKCE
    type: streamable-http
    url: https://mcp.linear.app/mcp
    auth: { type: oauth }            # add client_id/client_secret/scopes for IdPs without DCR
```

A `McpServerConfig` is `#[serde(deny_unknown_fields)]`. The legacy top-level `auth_token:` still works but warns; setting both `auth_token` and `auth` is a hard error.

---

## Transports

| Type | Behavior |
|---|---|
| `stdio` (default) | Spawns `command` with `args`/`env`; stderr is `Stdio::null()` |
| `sse` | Server-sent events over HTTP |
| `streamable-http` | rmcp streamable HTTP client; used for bearer and OAuth |

Servers start at boot and are process-wide. Which servers' tools reach a given agent is gated per profile by `mcps:` (a NameFilter; unknown MCP names are errors). Sub-agents inherit the same filter.

---

## Authentication

### Bearer

`auth: { type: bearer, token: "…" }` — a static bearer token. The legacy `auth_token:` form is normalized but deprecated.

### OAuth 2.1 (PKCE + DCR)

`auth: { type: oauth }`:
1. Bind the loopback callback listener first (ephemeral port)
2. Register the client dynamically (DCR) unless `client_id`/`client_secret` are supplied
3. Open the browser to the authorization URL
4. Receive the callback
5. Exchange the code for tokens with the PKCE verifier

Optional `client_id`, `client_secret`, `scopes` for providers without DCR (e.g. Google).

---

## Token cache

- Path: `<cache>/peakbot/mcp-auth/<server-name>.json`
- Permissions: `0o600` on Unix; a world-readable cache is **refused** on load with an explicit error
- Refresh is silent
- Under `$SSH_CONNECTION`, the browser is not opened; the auth URL is printed and the user forwards the callback port (`ssh -L <port>:127.0.0.1:<port>`)
- The cache holds bearer-equivalents; it is never logged

---

## Tool wrapping

MCP tools are wrapped the same as built-ins: `PurposeGate` then `TimeBudget`, and `LoggingToolDyn` for tracing. The budget is outermost so it covers the gate's JSON work and the timeout string is never mutated.

---

## Lifecycle and reload

- Loaded once at boot, process-wide; never reloaded mid-run
- `mcps:` is boot-only: a change in `config.yaml` is reported as `⚠ mcps change ignored — restart to apply.`
- A server that fails to start does not crash the process; its tools are absent
- An unknown tool name from a server is answered as a normal tool error the model can self-correct from

---

## Sub-agent MCP caveat

MCP servers are process-wide, so a **stateful** server sees the main agent's calls and every delegation on one connection. Delegation is sequential, so the calls never interleave, but a server with per-connection session state does not get per-subagent isolation.

---

## Local edition

The Local edition has no MCP. A non-empty `mcps:` is a parse error: `"MCP servers are not available in PeakBot on this phone"`.

---

## Known Behaviour / Constraints

- **Boot-only:** `mcps:` changes are reported and ignored until restart.
- **stderr is discarded:** stdio servers run with `Stdio::null()`.
- **Token cache is 0600 and enforced:** a world-readable cache is refused on load.
- **A dead server does not crash the process:** its tools are simply absent.

---

## Reference Docs

- `src/mcp_client.rs` — server connections, transports, stderr null
- `src/mcp_auth.rs` — OAuth flow, token cache `0o600`, SSH behavior
- `src/config/mod.rs` — `McpServerConfig`, auth types, `deny_unknown_fields`
- `src/tools/env.rs` — MCP name projection
- `src/providers/mod.rs` — `prepare_mcp_tools`, wrapping
- `tests/profile_mcp_agents_md.rs`
- `tests/config_v2_parse.rs`
- `agents.md` §MCP servers (root, verify against code)

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — config shape, transports, bearer/OAuth 2.1, token cache, tool wrapping, lifecycle, sub-agent caveat, Local rejection.
