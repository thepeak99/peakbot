# Release Notes (Working Draft)

This file is the working draft for the next release. When a version is tagged, this file is renamed to `<version>.md` and a new empty `current.md` is created.

## Changes

### Developer Experience

- Contributor guidance: `agents.md` now documents using `doc_search` to navigate the codebase by concept before falling back to broad manual searching, following hits with a targeted `file_read` because the source is authoritative, re-running `doc_index` on changed files or directories after editing indexed source, and skipping dependencies, generated files and build artifacts. The semantic index (`.peakbot/vectors.db`) stays local and git-ignored — it is never committed.

### Fixes

- Images: view_image results and assistant screenshots no longer stay blank after the temp image cache fills up or is cleared — cache writes are now atomic, an empty cache file is never served (and never cached as a broken image), and reopening a conversation rebuilds any missing image file from the transcript itself.
- Mobile: the Shifu mark moved from the conversation header to the top-left of the Chats list; title/layout is kept by letting the machine label truncate on narrow multi-machine screens.
