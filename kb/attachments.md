# Attachments — Uploads and Vision

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/attachments.rs`, `src/vision.rs`, `src/tools/view_image.rs`, `src/ui/web/uploads.rs`

---

## Summary

Attachments are files stored per conversation under `<uploads>/<convo>/<id>/<name>`. Two kinds exist: **Image** (png/jpeg/gif/webp, ≤10 MiB, magic-byte checked) and **File** (anything else). Images are delivered to vision models as inline parts; non-vision models get a path note. Uploads flow through `POST /api/uploads`; files are served back from a token-gated route. The `[img:]` grammar is how a TUI user attaches an image; the web UI uploads through the HTTP route. This file documents the storage layout, write path, grammar, projection, serving, and the `view_image` tool.

---

## Storage layout

- Files live at `<uploads>/<convo>/<id>/<name>` (id is a UUID; name is sanitized to be the on-disk leaf)
- `Attachment` is a reference: `{ id, convo, name, mime, size, kind }`; bytes are read at point of use, never carried in messages
- Only `UploadStore` constructs an attachment (via `describe`), so upload and lookup cannot drift
- `work/` is the agent-writable subfolder of a conversation dir; it is not a UUID, so it cannot collide with an upload id dir

---

## Kinds and limits

| Kind | Rule |
|---|---|
| Image | Magic bytes are PNG/JPEG/GIF/WEBP AND size ≤ `vision::MAX_IMAGE_BYTES` (10 MiB) |
| File | Everything else (incl. HEIC, SVG, an 11 MB PNG, PDFs) — delivered as a path reference |

Global defaults (boot-only): `general.uploads.max_file_mb` = 50 MB per file; `general.uploads.max_files` = 10 per message. The per-message cap applies to attachments + `[img:]` tokens together.

---

## Write path

`UploadStore::store`:
1. Sanitize `name`
2. Create a staging directory (`.{id}.staging`)
3. `take(max_bytes + 1)` — the only authoritative size check (a missing or lying declared size cannot overflow)
4. Write the body
5. Check size and declared extensions
6. Magic-sniff the media type
7. Atomically rename staging dir to the final dir

A failure leaves nothing published; the `StagingGuard` removes the staging directory on drop. The per-message count check (`TooMany`) runs **before** any copy, so a rejected batch leaves the store unchanged.

---

## `[img:]` grammar

`parse_img_tokens(text)` strips `[img:TOKEN]` and returns the stripped text plus raw tokens in order:
- `data:` tokens are a grammar error (rejected)
- `http(s)://` URLs are normal tokens (downloaded, then stored)
- Plain local paths are read from disk
- A bare word is invalid grammar
- An unterminated `[img:` stays literal

`[img:data:…]` is no longer accepted. In the TUI, `[img:/path]` and `[img:https://…]` copy the file/URL into the store.

---

## Turn projection

At turn build time, attachments become message parts in this order: ids, then tokens.
- **Vision model:** `UserContent::Image` (base64, `ImageDetail::Auto`) followed by a text part
- **Non-vision model:** only a text note listing absolute paths
- Every attachment is listed, by absolute path, in an `[Attached files — read them with your file tools]` note on the turn prompt (so a non-vision model can `file_read` it)

The image bytes are not stored in the transcript; they are read from disk when the turn is built.

---

## Serving

| Route | Method | Gate |
|---|---|---|
| `/api/uploads` | POST | Token-gated; uploads one file |
| `/api/uploads/{convo}/{id}` | GET | Token-gated; serves the file |

Failures: 413 (too large), 415 (unsupported media type). The SPA shows metadata chips (name, size, kind); bytes are not in the transcript.

---

## `view_image` tool

Registered only for the Anthropic provider with vision enabled (Anthropic's Messages transport carries images in tool results). Default base64 cap: 5 MiB (`max_image_base64_bytes`). The tool loads a local image and returns it as an image tool result; the agent sees the image on the next turn.

---

## Inputs by frontend

- **Web UI:** `POST /api/uploads` (multipart), then attachment ids on the message
- **TUI:** `[img:/path]` and `[img:https://…]` tokens
- **Desktop:** clipboard image paste goes through the desktop IPC `clipboard_image_png` (WEBKIT paste fallback), then the web upload route
- **Phone (Local edition):** same web upload route against the loopback `LocalCore`

---

## Known Behaviour / Constraints

- Images ≤10 MiB by default (magic-checked); larger images fall back to `File` kind and are delivered as a path note.
- `[img:data:…]` is a grammar error by design.
- An upload that fails validation leaves no partial file (staging guard).
- The Local edition's file tools can read attachments anywhere in the conversation folder and write only under `work/`.
- HEIC/SVG are not images for vision purposes (the supported list is narrow).

---

## Reference Docs

- `src/attachments.rs` — `Attachment`, `AttachmentKind`, `UploadStore`, `[img:]` parser, turn-note builder
- `src/vision.rs` — `MAX_IMAGE_BYTES`, `LoadedImage`, media-type inference
- `src/tools/view_image.rs` — `view_image` tool, 5 MiB cap
- `src/tools/workspace.rs` — `WORK_DIR`, confinement
- `src/ui/web/uploads.rs` — upload POST, serving GET
- `src/config/mod.rs` — `general.uploads` defaults
- `src/vision.rs` — `supports_vision_for`, `resolve_supports_vision`
- `tests/attachments_tests.rs`, `tests/uploads_http_tests.rs`, `tests/uploads_config_tests.rs`, `tests/scenarios/attachment_turn_tests.rs`

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — storage layout, kinds/limits, write path, `[img:]` grammar, turn projection, serving, `view_image`, inputs by frontend.
