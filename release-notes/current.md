# Release Notes (Working Draft)

This file is the working draft for the next release. When a version is tagged, this file is renamed to `<version>.md` and a new empty `current.md` is created.

## Changes

### Performance

- Conversation saving no longer rewrites the whole JSON file on every message, tool call and tool result. The live transcript stays in memory and is snapshotted once per turn — and again when you load a conversation, start a new one (including switching model or folder) or compact — so long tool-heavy turns stop hammering the disk. The conversation's first message still saves immediately (so a new chat appears in the list), and `/save`, rename and generated titles still write on demand. Tool rows that arrive just after a turn's snapshot are now written as soon as they land, rather than at the next save, when they are on the orchestrator lane. A failed save shows a visible warning; a later save retries the full snapshot while the rows are still in memory, but switching conversations or shutting down is the last chance for them. Closing PeakBot cleanly persists the in-flight turn where teardown runs; a hard kill leaves the last successful snapshot.

- Tool calls and results now survive mid-turn crashes. Orchestrator tool calls and their results are written to disk as they happen, rather than only at the end of the turn — if PeakBot is killed or power is lost mid-turn, those rows are in the saved conversation when you come back. Sub-agent turns add no extra snapshot writes, so multi-agent work stays on the same disk profile as before. Everything else is unchanged: the first message still saves immediately, boundary saves still happen, `/save` and rename still write on demand, failed saves still warn, and a clean shutdown still persists the in-flight turn.

### Cloud Mode

- **Cloud-first onboarding.** A fresh install with no config now starts in PeakBot Cloud instead of asking for a provider: on web, desktop, iOS and Android the first launch writes the built-in PeakBot Cloud config and shows the cloud sign-in screen, so a new device can be linked to your account straight away. After you sign in, the desktop and mobile apps restart into your chats; in a plain browser, restart PeakBot yourself to start chatting. An existing config is never touched — the cloud config is only created when there is no global config file, and a missing config starts this same cloud-first flow again.

### Developer Experience

- **Knowledge base.** The repo now carries a source-verified `kb/` — a self-contained agent knowledge base covering architecture, runtime, configuration, providers, tools, delegation, state, frontends, cloud/relay, remote profiles, security, desktop, mobile, build, testing, release, operations and contributor workflow. Start at `kb/agents.md`; `kb/project/open-issues.md` lists current unknowns. Documentation only — no product behaviour changed.
- Contributor guidance: `agents.md` now documents using `doc_search` to navigate the codebase by concept before falling back to broad manual searching, following hits with a targeted `file_read` because the source is authoritative, re-running `doc_index` on changed files or directories after editing indexed source, and skipping dependencies, generated files and build artifacts. The semantic index (`.peakbot/vectors.db`) stays local and git-ignored — it is never committed.

### UI

- **Session panel:** on a phone, the Context row now shows the actual token count next to the label (e.g. `92.1k / 200.0k`) beside the existing percentage and progress bar.

### Fixes

- Desktop (AppImage): children spawned by the desktop app now receive a sanitized environment that removes AppImage-specific variables, preserving normal host tools like git, podman, and Python. The web session token is now removed from the environment of all desktop children, including version checks, service commands, and process-inspection calls — uniform hygiene that eliminates accidental token exposure.
- Images: view_image results and assistant screenshots no longer stay blank after the temp image cache fills up or is cleared — cache writes are now atomic, an empty cache file is never served (and never cached as a broken image), and reopening a conversation rebuilds any missing image file from the transcript itself.
- Mobile: the Shifu mark moved from the conversation header to the top-left of the Chats list; title/layout is kept by letting the machine label truncate on narrow multi-machine screens.
- Linux/glibc: PeakBot now sets the `M_ARENA_MAX` allocator cap to 2 (the default on most systems is CPUs×8) before spinning up any worker threads, reducing and bounding the per-CPU heap fragmentation that made large long-running sessions grow much more than their working data. A non-empty `MALLOC_ARENA_MAX` environment variable is respected as the override/escape hatch; when the cap is applied the optimization logs at debug level.
- Chat memory: cold `view_image` results now persist just the file reference plus a short notice instead of the full base64 payload, dramatically reducing transcript size over time. Live orchestrator images and any rows whose reference could not be resolved still preserve the raw payload so nothing breaks. After the next save, elided images depend on the best-effort temp cache (so reopening an old conversation may lose images that were already cleaned out); stdio/export contain the notice and reference instead of base64; and downgrading to an older binary that doesn't understand the new references can drop them on save.
- Headless sessions: `notify_update` now skips cloning the entire AppState when there are no subscribers, avoiding wasted CPU in headless or zero-subscriber modes while preserving revision-based redraws and correct initial/live subscriber snapshots.
- Stop: stopping no longer restarts the agent from buffered background output or loses its second-press escalation, and it now interrupts /compact and retry backoff promptly.
- Web controls: Stop, pause, and resume in the web UI survive socket reconnects; Stop remains available while drafting, placed next to Queue — including on phone layouts.
