# Providers and Models

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/providers/mod.rs`, `src/config/model_registry.rs`, `src/vision.rs`, `src/hooks/session_hook.rs`

---

## Summary

PeakBot supports five provider types via the `DynAgent` enum: `openrouter`, `openai` (Responses API), `anthropic` (Messages API), `llamacpp`, and `ollama`. `create_provider` builds the agent, a `ProviderInfo`, an optional event receiver, and a `SessionHook`. Model aliases are declared per-provider; without an alias a model is addressable as `<provider>/<model>`. Vision support is gated by transport (Anthropic) or a conservative name table. Cost tracking works only for OpenRouter models.

---

## Provider types

| Type | Config key | API | Base URL | API key |
|---|---|---|---|---|
| `openrouter` | `type: openrouter` | OpenRouter chat completions | `https://openrouter.ai/api/v1` | Required |
| `openai` | `type: openai` | OpenAI **Responses** API | `https://api.openai.com/v1` | Required |
| `anthropic` | `type: anthropic` | Anthropic **Messages** API | `https://api.anthropic.com` | Optional |
| `llamacpp` | `type: llamacpp` | OpenAI **completions** API | `http://localhost:8080` | Optional |
| `ollama` | `type: ollama` | Ollama chat endpoint | `http://localhost:11434` | None |

`ProviderType` variants: `OpenRouter`, `OpenAI`, `Anthropic`, `LlamaCpp`, `Ollama`. Ollama is the only hookless variant (`Agent<_, ()>`), so it has no session events and no cost tracking.

---

## Model registry and aliases

- `providers:` is a list of `ProviderEntry` (name, type, api_key, base_url, models)
- `ModelEntry` fields: `name`, optional `alias`, `max_tokens`, `temperature`, `extra_params`, `prompt_caching`, `vision`, `context_size` (aliases `context_window_override` / `context_window`), `preserve_reasoning` (default true), `display_reasoning` (default false)
- **Alias rules:** declared `alias` wins, else `<provider>/<model>`. Aliases must match `^[A-Za-z0-9_./:-]+$`, be globally unique, and `unknown` is reserved. `resolve` is by alias; `find_by_wire_id(provider, model)` is the stable persistence key
- `resolve_boot` prefers a saved wire id that still exists, else the agent's configured model, and reports `unavailable`
- `context_size` falls back to `auto_detect_context_size`

---

## `/model` semantics

`/model` (no arg) lists aliases with the active one marked. `/model <alias>` starts a **new conversation** on that model (confirm overlay if the chat has content). The agent's `model:` is its **starting** model only — `/model` works in every conversation, including one running an agent with subagents. Sub-agents that inherit their agent's model follow the switched model.

Before the first message, the selection chip in the web UI can override the orchestrator's and each subagent's model; overrides travel with the conversation (`/new` keeps them, `/load` restores them).

---

## Vision support

`supports_vision_for(provider, model)` returns true for:
- Any `anthropic` provider model (transport carries images natively)
- Conservative name table for others: `gpt-4o`, `claude-3+`, `gemini`, `pixtral`, `llava`, `qwen-vl`

Per-model `vision: true|false` overrides auto-detection via `resolve_supports_vision`. Image attachments ≤10 MiB (png/jpeg/gif/webp, magic-byte checked) are delivered as inline `UserContent::Image` parts for vision models; for non-vision models only the text note listing absolute paths is sent.

The `view_image` tool is registered only for the Anthropic provider with vision enabled, using `max_image_base64_bytes` (default 5 MiB base64).

---

## Cost tracking

- Effective only when `general.cost_tracking` is true AND the active provider is OpenRouter
- Pricing is fetched from `https://openrouter.ai/api/v1/models`; unknown models fall back to Claude 3.7 Sonnet default pricing ($3/M input, $15/M output)
- Anthropic/Ollama never report cost (Anthropic has no hook-based cost; Ollama is hookless)
- `/stats` shows per-lane breakdown; sub-agent tokens roll into the parent lane-agnostically

---

## Retry and transient classification

Config: `max_retries=3`, initial 1000 ms, max 30000 ms, factor 2.0, no jitter.

Transient errors (retried): HTTP 408/429/5xx; `E::Instance` unless it is a `Refusal`; transport stream errors; provider/response messages containing 429/rate-limit/500/502/503/504/overloaded.

Not transient (not retried): `PromptCancelled`, `MaxTurnsError`, `UnknownToolCall`, `ToolError`, `ToolServerError`.

Main turn retries transient errors in place with backoff, re-deriving the attempt from the transcript tail so completed tool steps are not replayed.

---

## Refusal

`RefusalAwareHttp` wraps the shared client and turns an Anthropic `stop_reason: "refusal"` body into a typed `Refusal` error instead of an empty reply. The turn renders `❌ <refusal>` and never retries.

---

## Prompt caching and reasoning blocks (Anthropic)

`AnthropicCaching` = `off | manual | auto` (default) `| auto_1h`. Thinking-block capture defaults on (`preserve_reasoning` true), display defaults off. Provider-level overrides outrank model-level.

---

## Known Behaviour / Constraints

- **Ollama is hookless:** no session events, no cost tracking, no stop pending, no compaction gate, no pause. Sub-agents running Ollama are not pausable.
- **Non-streaming completions:** the model generates the entire response before PeakBot receives it. `general.http.read_timeout_secs` is a generation ceiling, not a turn ceiling.
- **Alias collision:** an alias that collides with another provider's model is an error; the literal `unknown` is reserved for wire protocol.

---

## Reference Docs

- `src/providers/mod.rs` — `DynAgent`, provider constructors, `add_builtin_tools` vision gate
- `src/config/model_registry.rs` — parsing, alias rules, `resolve_boot`
- `src/vision.rs` — `supports_vision_for`, `resolve_supports_vision`, `MAX_IMAGE_BYTES`
- `src/hooks/session_hook.rs` — cost tracking, compaction gate
- `src/providers/retry.rs` — transient classification
- `src/providers/refusal.rs` — refusal handling
- `src/selection.rs` — `/profile`/`/agent` commands
- `tests/config_v2_parse.rs`, `tests/scenarios/anthropic_provider_build.rs`, `tests/scenarios/reasoning_preservation.rs`

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — provider types, alias rules, `/model` semantics, vision gating, cost tracking, retry, refusal, caching.
