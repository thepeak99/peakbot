//! Contract tests for the PURE API surface of `peakbot run` (NIGERO plan
//! task T1; T2 turns them green).
//!
//! Everything here is written BEFORE `src/run.rs` exists, so the intended
//! RED is a compilation failure on the missing module
//! (`peakbot::run::{...}`) plus the not-yet-existing
//! `SessionStats::cumulative_output_tokens` helper — not test syntax, bad
//! constructors, or missing imports. Each test names the behaviour it
//! pins, so a future failure reads like a bug report.
//!
//! Scope of this slice (peakbot-NIGERO.md §2–§3): the pure contract only —
//! result JSON goldens, `validate_prompt`, `resolve_selection`,
//! `extract_response`, `extract_turn_error`, `project_usage`, `exit_code`,
//! `write_result`. The driver (`run_one_prompt`), `SessionStart` and
//! `Session::shutdown` live in their own host-gated target,
//! `tests/run_mode_driver.rs`.
//!
//! Harness template for the driver sketches:
//! `tests/turn_boundary_persistence.rs::full_turn_events_persist_with_tool_checkpoints`.

#![cfg(test)]

use peakbot::run::{
    RESULT_VERSION, RunOutcome, RunResult, RunUsage, exit_code, extract_response,
    extract_turn_error, project_usage, resolve_selection, validate_prompt, write_result,
};
use peakbot::ui::app_state::{AppState, ChatMessage, MessageRole, MessageSource};
use peakbot::{Config, SessionStats};
use uuid::Uuid;

// ─────────────────────────────────────────────────────────────────────────────
// Fixtures
// ─────────────────────────────────────────────────────────────────────────────

const GOLDEN_CONVO: &str = "11111111-2222-3333-4444-555555555555";

fn golden_convo() -> Uuid {
    Uuid::parse_str(GOLDEN_CONVO).expect("golden conversation id is a valid UUID")
}

fn golden_usage() -> RunUsage {
    RunUsage {
        input_tokens: 12,
        output_tokens: 34,
        cost_usd: 0.0012,
    }
}

fn golden_result(outcome: RunOutcome) -> RunResult {
    RunResult {
        v: RESULT_VERSION,
        conversation_id: golden_convo(),
        usage: golden_usage(),
        outcome,
    }
}

/// Write one result and return the exact bytes.
fn serialized_line(result: &RunResult) -> String {
    let mut buf: Vec<u8> = Vec::new();
    write_result(result, &mut buf).expect("write_result succeeds into a Vec");
    String::from_utf8(buf).expect("the line is UTF-8")
}

/// A multi-profile, one-remote catalog for the `resolve_selection` tests:
/// `alpha` (first local, two agents), `beta` (second local, one agent),
/// `nas-dev` (remote — unpinnable, never a default).
const SESSION_YAML: &str = r#"
providers:
  - name: ollama
    type: ollama
    models:
      - { name: llama3, alias: local }
general:
  context:
    enabled: false
profiles:
  alpha:
    agents:
      first:
        model: local
      second:
        model: local
  beta:
    agents:
      solo:
        model: local
  nas-dev:
    remote:
      url: https://nas.lan:7823
      token: tok123
      ca: sha256:3f9a0123456789abcdef0123456789abcdef0123456789abcdef0123456789ab
      profile: dev
"#;

fn session_config() -> Config {
    Config::parse(
        peakbot::config::resolve::Source {
            path: std::path::Path::new("/global/config.yaml"),
            text: SESSION_YAML,
        },
        None,
        &peakbot::config::resolve::ParseCtx { known_skills: &[] },
    )
    .expect("the session fixture config must parse")
}

// ─────────────────────────────────────────────────────────────────────────────
// §3 — Result JSON contract (serde goldens)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn result_version_is_one_and_ride_on_every_result() {
    assert_eq!(RESULT_VERSION, 1, "RESULT_VERSION is locked at 1");
    let result = golden_result(RunOutcome::Stopped);
    assert_eq!(result.v, RESULT_VERSION, "the wire `v` is RESULT_VERSION");
}

#[test]
fn ok_result_serializes_in_contract_field_order() {
    // Spec §3 golden: v, conversation_id, usage, then the flattened outcome
    // tag + its payload. Exact bytes — field order IS the contract.
    let result = golden_result(RunOutcome::Ok {
        response: Some("The ports are open.".to_string()),
    });
    assert_eq!(
        serialized_line(&result),
        format!(
            "{{\"v\":1,\"conversation_id\":\"{GOLDEN_CONVO}\",\"usage\":{{\"input_tokens\":12,\"output_tokens\":34,\"cost_usd\":0.0012}},\"outcome\":\"ok\",\"response\":\"The ports are open.\"}}\n"
        )
    );
}

#[test]
fn ok_result_with_blank_reply_serializes_null_response() {
    // EMPTY_REPLY_WARNING path: outcome ok, `response` present-but-null.
    let result = golden_result(RunOutcome::Ok { response: None });
    assert_eq!(
        serialized_line(&result),
        format!(
            "{{\"v\":1,\"conversation_id\":\"{GOLDEN_CONVO}\",\"usage\":{{\"input_tokens\":12,\"output_tokens\":34,\"cost_usd\":0.0012}},\"outcome\":\"ok\",\"response\":null}}\n"
        )
    );
}

#[test]
fn error_result_carries_the_error_string_and_no_response_field() {
    let result = golden_result(RunOutcome::Error {
        error: "❌ LLM request failed: boom".to_string(),
    });
    let line = serialized_line(&result);
    assert_eq!(
        line,
        format!(
            "{{\"v\":1,\"conversation_id\":\"{GOLDEN_CONVO}\",\"usage\":{{\"input_tokens\":12,\"output_tokens\":34,\"cost_usd\":0.0012}},\"outcome\":\"error\",\"error\":\"❌ LLM request failed: boom\"}}\n"
        )
    );
    let value: serde_json::Value = serde_json::from_str(line.trim()).expect("valid JSON");
    assert!(
        value.get("response").is_none(),
        "`response` must not exist on an error result"
    );
}

#[test]
fn stopped_result_carries_neither_response_nor_error() {
    let result = golden_result(RunOutcome::Stopped);
    let line = serialized_line(&result);
    assert_eq!(
        line,
        format!(
            "{{\"v\":1,\"conversation_id\":\"{GOLDEN_CONVO}\",\"usage\":{{\"input_tokens\":12,\"output_tokens\":34,\"cost_usd\":0.0012}},\"outcome\":\"stopped\"}}\n"
        )
    );
    let value: serde_json::Value = serde_json::from_str(line.trim()).expect("valid JSON");
    assert!(value.get("response").is_none() && value.get("error").is_none());
}

#[test]
fn write_result_emits_exactly_one_newline_terminated_line() {
    // A multi-line response must be escaped, never split the line; the
    // result ends with exactly one trailing newline.
    let result = golden_result(RunOutcome::Ok {
        response: Some("line one\nline two — naïve 日本語 🎉 \"quoted\"".to_string()),
    });
    let line = serialized_line(&result);
    assert!(line.ends_with('\n'), "the line is newline-terminated");
    assert!(
        !line.trim_end_matches('\n').contains('\n'),
        "the JSON body carries no raw newline; got: {line:?}"
    );
    let value: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
    assert_eq!(
        value["response"], "line one\nline two — naïve 日本語 🎉 \"quoted\"",
        "the free-text response survives escaping byte for byte"
    );
}

#[test]
fn conversation_id_serializes_as_a_uuid_string() {
    let result = golden_result(RunOutcome::Stopped);
    let line = serialized_line(&result);
    let value: serde_json::Value = serde_json::from_str(line.trim()).expect("valid JSON");
    assert_eq!(value["conversation_id"], serde_json::json!(GOLDEN_CONVO));
    assert!(
        Uuid::parse_str(value["conversation_id"].as_str().unwrap()).is_ok(),
        "the id parses back as a UUID"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// §2 — validate_prompt (stdin default, trim-empty → exit 2)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn validate_prompt_rejects_empty_and_whitespace_only_prompts() {
    for prompt in ["", " ", "\n", "\t", "  \n\t \n "] {
        assert!(
            validate_prompt(prompt).is_err(),
            "trim-empty prompt {prompt:?} must be rejected (exit 2, no JSON)"
        );
    }
}

#[test]
fn validate_prompt_preserves_a_valid_prompt_verbatim() {
    // The check is trim-EMPTY, not trim-normalize: leading/trailing
    // whitespace, newlines and unicode all survive byte for byte.
    for prompt in [
        "hello",
        "  padded prompt  ",
        "\nfirst line\nsecond line\n",
        "  日本語のプ롬プト 🎉  ",
        "/etc/passwd is a path, not a command",
    ] {
        let accepted = validate_prompt(prompt).expect("non-blank prompt is accepted");
        assert_eq!(accepted, prompt, "the original must survive verbatim");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// §2 — resolve_selection (default profile/agent, pin and agent behaviour)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn resolve_selection_defaults_to_first_local_profile_first_agent() {
    // The remote entry never becomes the default: alpha/first is the first
    // LOCAL profile's first agent.
    let selection = resolve_selection(&session_config().catalog, None, None)
        .expect("an unpinned selection resolves");
    assert_eq!(selection.profile, "alpha");
    assert_eq!(selection.agent, "first");
}

#[test]
fn resolve_selection_pin_selects_the_pinned_profile() {
    let selection =
        resolve_selection(&session_config().catalog, Some("beta"), None).expect("pin resolves");
    assert_eq!(selection.profile, "beta");
    assert_eq!(
        selection.agent, "solo",
        "the pin selects the profile; the agent defaults to its first"
    );
}

#[test]
fn resolve_selection_unknown_pin_errors() {
    let err = resolve_selection(&session_config().catalog, Some("ghost"), None)
        .expect_err("an unknown pin must fail loudly (exit 2)");
    assert!(
        err.contains("ghost"),
        "the error must name the offending pin; got: {err}"
    );
}

#[test]
fn resolve_selection_agent_resolves_within_the_selected_profile() {
    // Unpinned: the agent resolves inside the DEFAULT profile.
    let selection = resolve_selection(&session_config().catalog, None, Some("second"))
        .expect("alpha/second exists");
    assert_eq!(
        (selection.profile.as_str(), selection.agent.as_str()),
        ("alpha", "second")
    );

    // Pinned: the agent resolves inside the PINNED profile.
    let selection = resolve_selection(&session_config().catalog, Some("beta"), Some("solo"))
        .expect("beta/solo exists");
    assert_eq!(
        (selection.profile.as_str(), selection.agent.as_str()),
        ("beta", "solo")
    );
}

#[test]
fn resolve_selection_unknown_agent_errors() {
    // `solo` lives in beta, not in the default profile alpha: resolving it
    // there must fail, not silently fall back.
    let err = resolve_selection(&session_config().catalog, None, Some("solo"))
        .expect_err("alpha has no agent `solo`");
    assert!(
        err.contains("solo"),
        "the error names the agent; got: {err}"
    );
}

#[test]
fn resolve_selection_refuses_to_pin_a_remote_profile() {
    let err = resolve_selection(&session_config().catalog, Some("nas-dev"), None)
        .expect_err("a remote profile cannot be pinned");
    assert!(
        err.contains("nas-dev"),
        "the error names the offending pin; got: {err}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// §3 — extract_response (backward scan within the current turn)
// ─────────────────────────────────────────────────────────────────────────────

fn state_with(rows: Vec<(MessageRole, MessageSource, &str)>) -> AppState {
    let sm = peakbot::StateManager::new();
    sm.create_conversation(
        "Test".to_string(),
        "mock".to_string(),
        "mock-model".to_string(),
        "/tmp".to_string(),
    );
    // The `add_*` StateManager helpers hard-code their sources (System rows
    // are always Human), so the fixture builds each ChatMessage explicitly
    // and stamps the requested source — a SubAgent row must stay out of the
    // orchestrator lane.
    let mut state = sm.get_state();
    for (role, source, content) in rows {
        let msg = match role {
            MessageRole::User if source == MessageSource::Human => {
                ChatMessage::user(content.to_string())
            }
            MessageRole::User => ChatMessage::user_from_background(content.to_string(), vec![1]),
            MessageRole::Agent => ChatMessage::agent(content.to_string()),
            MessageRole::System => ChatMessage::system(content.to_string()),
            other => panic!("unsupported role in fixture: {other:?}"),
        };
        state.chat.add_message(msg.with_source(source));
    }
    state
}

#[test]
fn extract_response_returns_the_latest_orchestrator_agent_row() {
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "question"),
        (MessageRole::Agent, MessageSource::Human, "first draft"),
        (MessageRole::Agent, MessageSource::Human, "final answer"),
    ]);
    assert_eq!(
        extract_response(&state).as_deref(),
        Some("final answer"),
        "the newest orchestrator Agent row is the reply"
    );
}

#[test]
fn extract_response_stops_at_the_previous_turn_user_row() {
    // Everything before the last Human User row belongs to a previous turn.
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "old question"),
        (MessageRole::Agent, MessageSource::Human, "old answer"),
        (MessageRole::User, MessageSource::Human, "new question"),
    ]);
    assert_eq!(
        extract_response(&state),
        None,
        "the previous turn's reply is not this turn's response"
    );
}

#[test]
fn extract_response_skips_trailing_background_user_rows() {
    // Regression: a synthetic `[bg output]` user row appended AFTER the
    // reply must not hide the reply — Background User rows are skipped,
    // not treated as turn boundaries (§4: a bg drain can land in the tiny
    // window after end_turn, before teardown).
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "question"),
        (MessageRole::Agent, MessageSource::Human, "the reply"),
        (
            MessageRole::User,
            MessageSource::Background { proc_ids: vec![7] },
            "[bg output] process 7 exited",
        ),
    ]);
    assert_eq!(
        extract_response(&state).as_deref(),
        Some("the reply"),
        "the trailing Background User row must be skipped"
    );
}

#[test]
fn extract_response_ignores_subagent_lane_rows() {
    // The sub-agent's prose rides the transcript but is NOT the response;
    // the orchestrator's own row wins.
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "question"),
        (
            MessageRole::Agent,
            MessageSource::SubAgent {
                role: "scout".to_string(),
            },
            "subagent says hi",
        ),
        (
            MessageRole::Agent,
            MessageSource::Human,
            "orchestrator answer",
        ),
    ]);
    assert_eq!(
        extract_response(&state).as_deref(),
        Some("orchestrator answer")
    );
}

#[test]
fn extract_response_returns_none_for_a_subagent_only_turn() {
    // Sub-agent-only output: the delegate result is a tool result, not a
    // response — the orchestrator produced no prose, so the response is
    // null (outcome ok, `response: null`).
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "question"),
        (
            MessageRole::Agent,
            MessageSource::SubAgent {
                role: "scout".to_string(),
            },
            "subagent says hi",
        ),
    ]);
    assert_eq!(extract_response(&state), None);
}

#[test]
fn extract_response_returns_none_when_the_turn_has_no_reply() {
    // The EMPTY_REPLY_WARNING path: a System row only, no Agent row —
    // `response: null`, exit 0.
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "question"),
        (
            MessageRole::System,
            MessageSource::Human,
            "⚠ The model returned an empty reply, even after being asked again.",
        ),
    ]);
    assert_eq!(extract_response(&state), None);
}

#[test]
fn extract_response_returns_the_content_verbatim() {
    let verbatim = "  multi\nline — naïve 日本語 🎉 answer  ";
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "question"),
        (MessageRole::Agent, MessageSource::Human, verbatim),
    ]);
    assert_eq!(
        extract_response(&state).as_deref(),
        Some(verbatim),
        "no trimming, no normalisation — the row's content byte for byte"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// §3 — extract_turn_error (the ❌ convention)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn extract_turn_error_returns_the_first_error_row_in_the_current_turn() {
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "question"),
        (
            MessageRole::System,
            MessageSource::Human,
            "❌ LLM request failed: first",
        ),
        (
            MessageRole::System,
            MessageSource::Human,
            "❌ LLM request failed: second",
        ),
    ]);
    assert_eq!(
        extract_turn_error(&state),
        "❌ LLM request failed: first",
        "the FIRST current-turn ❌ System row wins"
    );
}

#[test]
fn extract_turn_error_falls_back_to_turn_failed() {
    // No ❌ row in the turn (e.g. a panic-backstop error that wrote no
    // convention row): the generic fallback, never an empty string.
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "question"),
        (
            MessageRole::System,
            MessageSource::Human,
            "something odd happened",
        ),
    ]);
    assert_eq!(extract_turn_error(&state), "turn failed");
}

#[test]
fn extract_turn_error_ignores_the_worked_for_row() {
    // The post-turn `⏱ worked for MM:SS` row must never match the ❌
    // convention.
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "question"),
        (
            MessageRole::System,
            MessageSource::Human,
            "⏱ worked for 00:05",
        ),
    ]);
    assert_eq!(extract_turn_error(&state), "turn failed");
}

#[test]
fn extract_turn_error_ignores_previous_turn_rows() {
    // A ❌ row from a previous turn is not this turn's error.
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "old question"),
        (MessageRole::System, MessageSource::Human, "❌ old failure"),
        (MessageRole::User, MessageSource::Human, "new question"),
    ]);
    assert_eq!(extract_turn_error(&state), "turn failed");
}

#[test]
fn extract_turn_error_ignores_subagent_lane_rows() {
    let state = state_with(vec![
        (MessageRole::User, MessageSource::Human, "question"),
        (
            MessageRole::System,
            MessageSource::SubAgent {
                role: "scout".to_string(),
            },
            "❌ subagent blew up",
        ),
    ]);
    assert_eq!(
        extract_turn_error(&state),
        "turn failed",
        "only orchestrator-lane ❌ rows count"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// §3 — usage projection (cumulative across ALL requests and lanes)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn project_usage_sums_cumulative_tokens_across_all_requests_and_lanes() {
    let mut stats = SessionStats::new();
    let generation = stats.compaction_generation();
    stats.add_request("orchestrator", 100, 20, 0.01, generation);
    stats.add_request("scout", 300, 40, 0.02, generation); // sub-agent lane counts too
    stats.add_request("orchestrator", 500, 60, 0.03, generation);

    let usage = project_usage(&stats);
    assert_eq!(usage.input_tokens, 900, "cumulative input across all lanes");
    assert_eq!(
        usage.output_tokens, 120,
        "cumulative output across all lanes"
    );
    assert!(
        (usage.cost_usd - 0.06).abs() < 1e-9,
        "total cost; got {}",
        usage.cost_usd
    );
    assert_ne!(
        usage.input_tokens,
        stats.total_input_tokens(),
        "AppState.stats.total_* are LAST-request values — the projection \
         must not read them (last request is 500, not 900)"
    );
}

#[test]
fn session_stats_has_a_symmetric_cumulative_output_helper() {
    // `cumulative_input_tokens()` exists; the run contract needs the
    // symmetric output sum. The flat `total_output_tokens()` stays the
    // LAST request's value.
    let mut stats = SessionStats::new();
    let generation = stats.compaction_generation();
    stats.add_request("orchestrator", 7, 3, 0.0, generation);
    stats.add_request("orchestrator", 11, 5, 0.0, generation);

    assert_eq!(stats.cumulative_input_tokens(), 18);
    assert_eq!(
        stats.cumulative_output_tokens(),
        8,
        "the symmetric cumulative helper must sum every request's output"
    );
    assert_eq!(
        stats.total_output_tokens(),
        5,
        "the flat total keeps its last-request meaning"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// §2 — exit-code mapping
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn exit_code_maps_ok_error_stopped_to_zero_one_three() {
    // The locked interface is `exit_code(&RunOutcome) -> i32` — the
    // flattened result outcome, not the flat TurnOutcome. Ok maps to 0
    // whether or not the turn produced a response.
    assert_eq!(exit_code(&RunOutcome::Ok { response: None }), 0);
    assert_eq!(
        exit_code(&RunOutcome::Ok {
            response: Some("reply".to_string())
        }),
        0
    );
    assert_eq!(
        exit_code(&RunOutcome::Error {
            error: "boom".to_string()
        }),
        1
    );
    assert_eq!(exit_code(&RunOutcome::Stopped), 3);
}
