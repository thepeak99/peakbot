# PeakBot — Agent Knowledge Base

**Project:** PeakBot — a single-binary Rust AI assistant with web, TUI and stdio frontends; it also ships as a desktop app and an Android/iOS app backed by the same core.
**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** this index and the pinned sources linked from each domain file
**Snapshot:** PeakBot 0.30.0 at `019720f5aee8f8d26b64640b2241714d5d4f4d00` (verified 2026-12-01)
**Maintained by:** Exe Zulliger (exe@patchnotes.com)

This knowledge base is the ground truth for all work done on PeakBot. It is structured for agent consumption — each file is self-contained, factual, and current as of the last-updated date above.

---

## How to Use This KB

The KB is **ambient context** for the whole project — not just for KB-maintenance tasks. Any time you are working on this project, regardless of which workspace or repository you are in, follow this cycle:

1. **Read** — read this file and `project/open-issues.md` before starting any non-trivial task. When tracker status matters, also read `project/issues.md`.
2. **Work** — do the task.
3. **Update** — before finishing, update any KB file where you learned something new. If you discovered a config value, an API behaviour, a constraint, a decision, or a new open question during the task, write it into the relevant domain file now. Do not wait for a dedicated "update the KB" task.
4. **Commit** — stage and commit all modified KB files before closing the session: `docs(kb): <what changed> (#<issue>)`.

Each file states its own `last_updated` and `confidence` (verified / inferred / speculative). Files prefixed with `⚠️` in the directory map contain open questions or known blockers. When updating a file, increment its `last_updated` and add a line to its `## Changelog`.

### Task routing

| If you are asking… | Read |
|---|---|
| What is PeakBot; how does it boot; host vs Local? | `architecture.md` |
| What happens in a turn; why did it stop/compact? | `runtime.md` |
| Where is a conversation stored; when is it saved; sticky sessions? | `state.md` |
| Which config keys exist; why did my edit not apply? | `config.md` |
| Which model/provider; aliases; why $0 cost; why refusal? | `providers.md` |
| Which tools does an agent have; why is one missing? | `tools.md` |
| How do profiles/agents/subagents work; isolation; pause/stop? | `delegation.md` |
| Vector search; skills; the memory feature | `knowledge.md` |
| Uploads; images; `[img:]`; vision | `attachments.md` |
| MCP servers; transports; OAuth | `mcp.md` |
| Web routes; WS/delta; SPA; TUI/stdio; slash commands | `frontends.md` |
| Cloud sign-in; device enrollment; cloud-first boot | `cloud.md` |
| Cloud protocol constants; relay server; deployment | `cloud-relay.md` |
| Another PeakBot as a profile; remote cache | `remote.md` |
| Tokens; TLS/CA; sandbox; secrets; IPC | `security.md` |
| Desktop app; sidecar; updater; tray | `desktop.md` |
| Phone app; LocalCore; keystore; Android/iOS build | `mobile.md` |
| Build; Docker; dev loop | `build.md` |
| Tests; CI gates; snapshots | `testing.md` |
| Release; 10 assets; signing; publishing; Discord | `release.md` |
| Install; service; paths; troubleshooting | `operations.md` |
| Worktree; PR; pre-commit; KB maintenance/validation | `contributing.md` |
| Glossary; canonical source; doc conflicts; env/flags | `reference.md` |
| What is broken/unknown right now? | `project/open-issues.md` + `project/issues.md` |

---

## Agent Behaviour Rules

These rules apply to every task an agent executes on this project, in any repository.

1. **Always end every task with a resource summary.** List every resource created or modified with a URL or path.
2. **Read this file and `project/open-issues.md` before starting any non-trivial task.** Also `project/issues.md` when tracker status matters.
3. **Close the ticket when the work is done**, unless acceptance criteria are explicitly unmet.
4. **Never leave structured data in a partial state.**
5. **Update the KB whenever something is learned during a task — not only when the task is "about" the KB.**
6. **Every KB file must have a `## Reference Docs` section** citing the origin of each piece of information.
7. **Commit KB changes after every task** with `docs(kb): …` on a PR branch; add a `release-notes/current.md` line under Developer Experience.
8. **If a direct fetch is blocked, use the browser MCP** (`fetch_page` / `navigate`).
9. **The KB is shared across all workspaces in this project** (root, `desktop/`, `mobile/`, `crates/`). Even when working in a workspace that does not host the KB files, read the KB before starting and update it if anything was learned.
10. **Flag stale content.** If a file's `last_updated` is more than 30 days old and you have newer information, update it and archive the old content under `## Previous State` with a date label.
11. **Use confidence labels honestly.** `verified` = checked against live source at the pinned commit or official doc. `inferred` = reasoned from code or indirect evidence. `speculative` = educated guess — add `⚠️` to the directory map entry until verified.
12. **Never delete open questions without answering them.** Mark resolved questions with ✅ and the resolution date; leave them in place.
13. **Pin to the commit; code wins.** The snapshot pin is `0.30.0 @ 019720f5… (2026-12-01)`. If code and KB disagree, code wins — fix the KB.
14. **One fact, one home.** Cross-link, don't copy. A duplicated table or paragraph is a defect.
15. **No secrets, no absolute local paths, no internal reports, no generated artifacts.** Use placeholders for token values.
16. **Validate before commit.** Run the checks in [contributing.md](contributing.md#validating-the-kb); fix all failures.
17. **Never infer implementation from a closed issue.** Verify against code/tests; use the tracker vocabulary in `project/issues.md`.
18. **≤250 lines per file.** If a file needs more, split by focus or move exhaustive enumeration to a pointer.

---

## Maintaining This KB

Everything you need to maintain this KB is inside this repository. You do not need any external tool or skill installed. The template `_templates/new-file.md` is copied verbatim and must not be edited.

### Adding a new domain file

1. Copy `_templates/new-file.md` to the appropriate location in `kb/`.
2. Fill in `last_updated`, `confidence`, and `source_of_truth` at the top.
3. Write the `## Summary` section first — one paragraph explaining what this domain is and why agents need to know about it.
4. Fill in the topic sections with factual, present-tense prose.
5. Add a `## Reference Docs` section citing every source used.
6. Add an initial entry to `## Changelog`.
7. Add the new file to the **Directory Map** below with a one-line annotation.
8. If the file contains a blocker, prefix its directory map entry with `⚠️`.
9. Commit with `docs(kb): add <topic> file (#<issue>)`.

### Updating an existing file

1. Edit the relevant section with the new information.
2. Add the source to `## Reference Docs`.
3. Increment `last_updated` to today's date.
4. Append a line to `## Changelog` describing what changed and why.
5. If a previously open question is now answered, mark it ✅ inline with the date.
6. If the overall status of an area changed, update the **Quick Status Summary** table.
7. Commit.

### Resolving a blocker

1. Update the relevant domain file (mark the open question ✅, update the section).
2. Remove the item from `project/open-issues.md`.
3. Remove the `⚠️` prefix from the directory map entry if the file no longer has blockers.
4. Update the Quick Status Summary table.
5. Commit all modified files together.

### Documentation conventions

- **Dates:** absolute `YYYY-MM-DD` only. `last_updated` equals the latest Changelog date.
- **Paths:** repo-relative in backticks (`src/state/state_manager.rs`). No absolute local filesystem paths, no temporary-report paths, no `file://`.
- **Links:** relative within `kb/` (`architecture.md`, `project/open-issues.md#oi-01`) or absolute `https://`.
- **Docs vs code:** code/tests at the pinned commit win. Record a stale doc in `reference.md`; state the current behavior in the owner file.
- **Issues:** use the tracker vocabulary from `project/issues.md`; link `project/issues.md` for tracker state.
- **No secrets:** never record token values, webhook URLs, chat IDs, private keys, CA private keys, real CA pins, API keys, or signing passwords. Use `…` / `sha256:<64 hex>` / `?token=…`.
- **No generated artifacts:** no `web/dist`, `target/`, `output/`, vector DB, build logs, snapshots, or JSON dumps.
- **No internal reports:** never cite internal research reports or copy their text; cite the code/test/doc the report led you to.
- **No speculative roadmap:** state current behavior and link a tracker issue if one exists.

Validation commands live in [contributing.md](contributing.md#validating-the-kb). Run them before every KB commit.

---

## Directory Map

```
kb/
├── agents.md                         ← index: rules, map, status, links, people, routing
├── _templates/
│   └── new-file.md                   ← verbatim file template (copy to add a new file; do not edit)
├── project/
│   ├── ⚠️ open-issues.md             ← ALL current blockers and open questions (OI-01…OI-07)
│   ├── repos.md                      ← repos, workspaces, artifact hosts
│   └── issues.md                     ← dated Gitea snapshot (52 open / 69 closed; 1 open PR)
├── architecture.md                   ← crates, editions, boot, sessions, paths, logging
├── runtime.md                        ← turn loop, hooks/lanes, compaction, prompts, stop/pause
├── state.md                          ← StateManager, persistence boundaries, storage, reaping
├── config.md                         ← schema, defaults, validation, migration, reload
├── providers.md                      ← providers, aliases, vision, cost, retry, refusal, caching
├── ⚠️ tools.md                       ← registration, filters, PurposeGate, TimeBudget, bg registry
├── ⚠️ delegation.md                  ← profiles/agents/subagents, selection, isolation, pause
├── knowledge.md                      ← vector store, skills, memory feature
├── attachments.md                    ← uploads, kinds, limits, [img:], projection, serving
├── mcp.md                            ← MCP transports, auth/OAuth, lifecycle, filtering
├── frontends.md                      ← web routes/WS/delta/SPA, TUI/stdio, slash commands
├── ⚠️ cloud.md                       ← Cloud Mode client, actor, enrollment, secrets, cloud-first
├── ⚠️ cloud-relay.md                 ← protocol constants, relay server, deployment unknowns
├── ⚠️ remote.md                      ← remote profiles, relay client, proxy, SPA cache/delta
├── ⚠️ security.md                    ← trust boundaries, tokens, TLS/CA, confinement, secrets
├── ⚠️ desktop.md                     ← sidecar, IPC, updater, tray, packaging, OS trust
├── ⚠️ mobile.md                      ← LocalCore, keystore, cloud attach, Android/iOS build
├── build.md                          ← Makefile, Dockerfiles, dev loop, artifacts
├── testing.md                        ← test suites, gates, snapshots, static contracts
├── ⚠️ release.md                     ← versioning, 10 assets, publishing, signing, Discord
├── ⚠️ operations.md                  ← install, service, paths, logging, troubleshooting
├── contributing.md                   ← worktree, pre-commit, docs governance, validation
└── reference.md                      ← source map, glossary, env/flags, conflict ledger
```

---

## Quick Status Summary (2026-12-01)

| Area | State | Blocker |
|---|---|---|
| Architecture & editions | verified | ✅ none |
| Runtime, hooks, compaction, prompts | verified | ✅ none |
| State & persistence | verified | ✅ none |
| Config, migration, reload | verified | ✅ none |
| Providers, models, vision, cost | verified | ✅ none |
| Tools, gates, background | verified | OI-06 |
| Delegation & isolation | verified | OI-06 |
| Knowledge (vector/skills/memory) | verified | ✅ none |
| Attachments & vision | verified | ✅ none |
| MCP | verified | ✅ none |
| Frontends & web API | verified | ✅ none |
| Cloud client | verified | OI-04 |
| Cloud relay & protocol | verified (code) | OI-01, OI-05 |
| Remote profiles & cache | verified | OI-04 |
| Security & trust | verified | OI-02, OI-06 |
| Desktop | verified | OI-02, OI-03, OI-04 |
| Mobile | verified | OI-03 |
| Build & dev loop | verified | ✅ none |
| Testing & CI | verified | ✅ none |
| Release & publishing | verified | OI-07 |
| Operations & install | verified | OI-01 |
| Project tracker & KB | snapshot | OI-06 (PR #354) |

---

## Key External Links

| Resource | URL |
|---|---|
| Primary repo (Gitea) | https://git.patchnotes.com/ai-bots/peakbot |
| Issues | https://git.patchnotes.com/ai-bots/peakbot/issues |
| Pull requests | https://git.patchnotes.com/ai-bots/peakbot/pulls |
| GitHub mirror | https://github.com/thepeak99/peakbot |
| Release artifacts (shifu) | https://shifu.patchnotes.com/ |

---

## People

| Name | Email | Company | Role in Project |
|---|---|---|---|
| Exe Zulliger | exe@patchnotes.com | Patchnotes | Maintainer / owner |
| PeakBot | peakbot@patchnotes.com | — | Automation agent (agent commits/PRs) |
| agu | agu@patchnotes.com | Patchnotes | Contributor |
