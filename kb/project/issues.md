# Issues — Tracker Snapshot

**last_updated:** 2026-12-01
**confidence:** verified (snapshot via Gitea API)
**source_of_truth:** Gitea issue tracker at https://git.patchnotes.com/ai-bots/peakbot/issues

---

## Summary

This file is a **dated snapshot** of the Gitea tracker, fetched 2026-12-01 via GET-only API calls. Counts: **52 open issues**, **69 closed issues**, **1 open PR**, **382 closed PRs**. This snapshot is stale as soon as it is written; re-fetch before relying on it for current status.

**Tracker vocabulary (use exactly one of these):**

| Status | Meaning |
|---|---|
| `open` | Tracker says open |
| `closed-implemented` | Closed and code/tests at HEAD prove the behavior |
| `closed-superseded` | Closed because the design changed; replacement named |
| `closed-not-implemented` | Closed but code still lacks it |
| `unknown` | Cannot determine from the repo; becomes an OI or is omitted |

Never write "fixed" without a code/test citation. Never infer implementation from a closed issue.

---

## Key open issues

| Issue | Status | Title | Evidence | KB file |
|---|---|---|---|---|
| https://git.patchnotes.com/ai-bots/peakbot/issues/354 | open (PR) | feat: file sandbox v1 — profile-aware write policy for file tools | PR open since 2026-10-02; code unchanged | `kb/tools.md`, `kb/security.md` (OI-06) |
| https://git.patchnotes.com/ai-bots/peakbot/issues/378 | open | security: token-off on loopback lets any local website/process drive the agent via WebSocket | Issue open; no code change | `kb/security.md` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/380 | open | tracking: PeakBot Desktop follow-ups (tabs, HTTPS, settings) | Tracking issue; multiple sub-items | `kb/desktop.md` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/495 | open | security: audit cloud mode for host-injection and auto-trust bugs | Issue open; no code change | `kb/cloud.md` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/498 | open | bug(mobile-web): working directory displayed twice in the UI | Issue open | `kb/mobile.md` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/499 | open | bug(mobile): numeric session/context counter missing on iOS and Android | Issue open | `kb/mobile.md` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/500 | open | feat(mobile): queue outgoing messages while offline | Issue open | `kb/mobile.md` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/501 | open | feat(mobile): queue file uploads while offline | Issue open | `kb/mobile.md` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/502 | open | Investigate AppImage shared-library issues (git requires LD_LIBRARY_PATH) | Issue open | `kb/desktop.md` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/503 | open | Allow MCP servers per repository | Issue open | `kb/mcp.md` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/504 | open | Support configuration push/pull for cloud servers | Issue open | `kb/cloud.md` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/505 | open | Add a marketplace for teams, skills, and MCP servers | Issue open | — |

Other open issues (not key): #382, #308, #293, #289, #286, #278, #273, #272, #258, #257, #256, #255, #252, #250, #221, #208, #196, #174, #165, #164, #143, #133, #132, #131, #130, #129, #128, #127, #123, #122, #119, #115, #109, #102, #99, #93, #50.

---

## Closed issues with notable outcomes

| Issue | Status | Title | Why notable |
|---|---|---|---|
| https://git.patchnotes.com/ai-bots/peakbot/issues/249 | closed-implemented | perf(storage): stop re-serialising the entire conversation on every single event | PR #506 implemented turn-boundary persistence at HEAD |
| https://git.patchnotes.com/ai-bots/peakbot/issues/493 | closed-implemented | feat: add cloud-first onboarding | Implemented at HEAD; `CLOUD_FIRST_CONFIG` in `src/boot.rs` |
| https://git.patchnotes.com/ai-bots/peakbot/issues/374 | closed-not-implemented | bug(desktop): background service detection fails when PeakBot runs with --tls | The HTTPS readiness probe is still a bare TCP connect (`desktop/core/src/sys.rs:238-248`); no TLS check. OI-02 documents the uncertainty. |
| https://git.patchnotes.com/ai-bots/peakbot/issues/377 | closed-superseded | feat(desktop): settings page — HTTP/HTTPS, token, background service, remote accounts | The bundled settings page was removed; settings moved to the web UI. DESIGN.md §12 notes "Superseded in part". |

---

## Open-but-literal-contract-not-implemented

| Issue | Note |
|---|---|
| https://git.patchnotes.com/ai-bots/peakbot/issues/164 | "feat(ui/web): render local images referenced by the agent in markdown replies" — open but not implemented; the web UI shows image tool results via `view_image` but not `![]()` markdown with local paths. |

---

## Regeneration

To regenerate this snapshot (GET-only, no mutations):

```bash
#-- Verify env
echo $GITEA_URL $GITEA_TOKEN  # never print the token in the KB

#-- Open/closed counts (Gitea API)
curl -s -H "Authorization: token $GITEA_TOKEN" "$GITEA_URL/api/v1/repos/ai-bots/peakbot" | jq '.open_issues_count'
curl -s -H "Authorization: token $GITEA_TOKEN" "$GITEA_URL/api/v1/repos/ai-bots/peakbot/issues?state=open&type=issues&limit=50" | jq 'length'
curl -s -H "Authorization: token $GITEA_TOKEN" "$GITEA_URL/api/v1/repos/ai-bots/peakbot/pulls?state=open&limit=50" | jq 'length'
```

Use `jq '.open_issues_count'` on the repo info endpoint for the total, then paginate the issues and pulls endpoints separately to distinguish issues from PRs.

---

## Reference Docs

- Gitea API (used 2026-12-01): repo info, `/issues?state=open&type=issues`, `/issues?state=closed&type=issues`, `/pulls?state=open`, `/pulls?state=closed`
- Code paths: `src/state/state_manager.rs` (turn-boundary persistence), `src/boot.rs` (cloud-first), `desktop/core/src/sys.rs` (HTTPS readiness)
- `kb/project/open-issues.md` — knowledge unknowns derived from tracker state

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — snapshot from Gitea API (52 open / 69 closed issues; 1 open PR / 382 closed PRs); key open table; closed-not-implemented and closed-superseded flags; regeneration commands.
