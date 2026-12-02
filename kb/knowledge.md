# Knowledge — Vector Store, Skills, Memory

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/vector/`, `docs/vector-db.md`, `src/skills/`, `src/config/mod.rs`, `src/lib.rs`

---

## Summary

Three "knowledge" features change what an agent can retrieve or read: the semantic vector store (`doc_index`/`doc_search`), Agent Skills (discovered `SKILL.md` packages), and the `memory.md` feature (a persistent memory file the agent appends to). This file documents each feature's contract, configuration, and the current limitations at the pinned commit.

---

## Vector store

- **Engine:** `ruvector-core` `VectorDB` (HNSW + redb) behind `Arc`, with an `EmbeddingsClient` hitting any OpenAI-compatible `/v1/embeddings` endpoint
- **Lazy creation:** the DB is created on first write — enabling `vector_db:` touches no disk until the first chunk is indexed
- **Shared handle registry:** one DB per resolved `db_path`, shared across profiles/reloads; the same `db_path` with different embeddings in two profiles is a parse error
- **Search:** `doc_search` (default `k=5`, `DEFAULT_K=5`); Cosine distance; chunk size 1000 chars, overlap 200
- **Repo-contained contract:** inside a git repo, IDs are repo-relative, discovery is gitignore-aware, and pending/HEAD/stamp reconcile runs; only files inside that repo are indexable
- **Local contract:** outside any repo, IDs are absolute local paths, plain discovery, no git/state
- **Reconcile:** at turn start (non-blocking, repo-anchored store only) and before doc tools
- **v1/v2:** a populated v1 DB is searchable but writes `MigrationRequired`; there is **no in-place v1→v2 migration at HEAD**
- **Merge driver:** `peakbot vectors merge-driver` — "ours wins" / theirs-only / deterministic manifest / pending marker / Windows close instances

The DB lives at `.peakbot/vectors.db` — local, git-ignored, never committed; every checkout builds its own.

---

## Agent Skills

- **Package:** a directory containing a `SKILL.md` file (plus optional `scripts/`, `references/`, `assets/`)
- **Discovery:** `~/.agents/skills` (global) then `<cwd>/.agents/skills` (local); system prompt lists them; read on demand
- **Parser:** frontmatter `name`/`description`; a bad skill is skipped, not fatal
- **Filters:** `skills:` on the agent (NameFilter; unknown skill names are warnings)
- **Refresh:** discovery re-runs on every session verb (`/new`, `/model`, `/cd`, `/load`)
- **Local edition:** discovers **none** — `load_default_skills` returns an empty registry in a non-host build, whatever the working directory holds, on boot and reload
- **`allowed-tools`:** the frontmatter line is surfaced in the skill section

Prefer skills or MCP servers over baking tools into the binary.

---

## `memory.md` feature

- Enabled per profile via `profile.memory.enabled: true`
- The agent's prompt includes a memory workflow section when enabled AND `file_create` is registered
- Threshold: `profile.memory.threshold_bytes` (default 51,200 bytes)
- The feature lets the agent append persistent memory to a `memory.md` file in the session cwd; it is not a tool — the workflow is in the prompt
- The memory section is part of the main agent's prompt recipe (see `runtime.md`); sub-agents do not get it

---

## Known Behaviour / Constraints

- **Vector store is opt-in:** absent `vector_db:` means no `doc_index`/`doc_search` tools are registered.
- **Rejected by the Local edition:** `vector_db:` is a parse error on Local ("vector databases are not available in PeakBot on this phone").
- **No in-place migration:** a v1 DB must be rebuilt; the KB does not claim automatic migration.
- **Skills are prompt context, not tools:** a skill's scripts run via `bash` (host edition); on Local there is no shell, so only its text guidance applies.
- **`memory.md` is per-profile and per-cwd:** the file lives where the session runs; different cwds see different memory files.

---

## Reference Docs

- `src/vector/mod.rs` — `VectorStore`, handle registry
- `src/vector/` — chunking, embeddings client, parse
- `docs/vector-db.md` — authoritative vector store contract per mode
- `src/skills/discovery.rs` — skill discovery, Local edition empty registry
- `src/skills/` — `SKILL.md` parser
- `src/config/mod.rs` — memory defaults, `vector_db` validation
- `src/lib.rs` — prompt assembly (memory section)
- `src/tools/doc_index.rs`, `src/tools/doc_search.rs`
- `src/skills` inline tests, `tests/vector_*`

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — vector store contract (repo/local, lazy create, no in-place migration), skills discovery/parser/filters, memory feature.
