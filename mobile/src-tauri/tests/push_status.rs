//! RED contract tests — the push DTOs of `mobile/src-tauri/src/push.rs`
//! (Android push slice 3). The file does not exist yet, so every test
//! fails on the missing `push` module — the RIGHT reason.
//!
//! Locked ownership: **Kotlin owns token + enabled + OS permission.**
//! The native DTO (`NativePushStatus`) may hold the token privately and
//! Debug-redacts it (§C pattern, like `PushToken`/`Seed`); the JS-facing
//! `PushStatus` carries EXACTLY `enabled` + `permission` — no token, no
//! cloud, no bearer, ever. The permission values are the source's three:
//! `granted` / `denied` / `prompt`.
//!
//! Expected pub surface (the contract this file compiles against — the
//! implementation handoff must expose exactly this):
//!   pub enum Permission { Granted, Denied, Prompt }
//!       // serde lowercase: "granted" | "denied" | "prompt"; PartialEq
//!   pub struct PushStatus { pub enabled: bool, pub permission: Permission }
//!       // Serialize — this is the JSON the JS `push_status` command
//!       // returns; exactly two keys on the wire.
//!   pub struct NativePushStatus { /* token, enabled, permission */ }
//!       // Deserialize (the Kotlin plugin's getStatus JSON) + Debug that
//!       // REDACTS the token; the token field itself stays private.
//!   `mod push` must be `pub mod push` for this integration test to see
//!   it (the pass-A grep `'mod push'` matches either spelling).
//!
//! The command-level wiring (push.rs calls the Kotlin plugin, returns the
//! sanitized status) is locked by the pass-A contract script; the web
//! half by web/src/push.test.ts.
//!
//! Run: cargo test -p peakbot-mobile  (CI `desktop` job — the host needs
//! the webkit2gtk/glib system deps, absent on a bare dev machine).

use peakbot_mobile_lib::push::{NativePushStatus, Permission, PushStatus};

#[test]
fn push_status_serializes_to_exactly_enabled_and_permission() {
    let on = serde_json::to_value(PushStatus {
        enabled: true,
        permission: Permission::Granted,
    })
    .expect("serialize");
    assert_eq!(
        on,
        serde_json::json!({ "enabled": true, "permission": "granted" })
    );
    assert_eq!(
        on.as_object().expect("object").len(),
        2,
        "exactly two keys — the JS-facing shape carries nothing else"
    );
    assert!(
        on.get("token").is_none() && on.get("cloud").is_none() && on.get("bearer").is_none(),
        "no token/cloud/bearer on the wire: {on}"
    );

    let off = serde_json::to_value(PushStatus {
        enabled: false,
        permission: Permission::Prompt,
    })
    .expect("serialize");
    assert_eq!(
        off,
        serde_json::json!({ "enabled": false, "permission": "prompt" })
    );
}

#[test]
fn permission_serializes_to_the_three_source_values() {
    assert_eq!(
        serde_json::to_value(Permission::Granted).unwrap(),
        serde_json::json!("granted")
    );
    assert_eq!(
        serde_json::to_value(Permission::Denied).unwrap(),
        serde_json::json!("denied")
    );
    assert_eq!(
        serde_json::to_value(Permission::Prompt).unwrap(),
        serde_json::json!("prompt")
    );
    // Round trip back: the wire spelling is the source's, not an alias.
    for (value, want) in [
        ("granted", Permission::Granted),
        ("denied", Permission::Denied),
        ("prompt", Permission::Prompt),
    ] {
        let got: Permission = serde_json::from_value(serde_json::json!(value)).expect("round trip");
        assert_eq!(got, want, "{value} round-trips");
    }
}

#[test]
fn native_push_status_debug_redacts_the_token() {
    // The Kotlin plugin's getStatus JSON — the token rides the native
    // DTO and must NEVER appear in a Debug rendering (logs, panics).
    let native: NativePushStatus =
        serde_json::from_str(r#"{"token":"fcm-secret-xyz","enabled":true,"permission":"granted"}"#)
            .expect("the Kotlin wire shape parses");
    let dbg = format!("{native:?}");
    assert!(
        !dbg.contains("fcm-secret-xyz"),
        "Debug must not leak the token: {dbg}"
    );
    assert!(
        dbg.contains("NativePushStatus"),
        "Debug still identifies the type: {dbg}"
    );
}

#[test]
fn native_push_status_rejects_a_malformed_wire_shape() {
    // Malformed native data is an error (the command fails ⇒ the web
    // maps it to unavailable) — never a silent default.
    assert!(
        serde_json::from_str::<NativePushStatus>(
            r#"{"token":"t","enabled":true,"permission":"weird"}"#
        )
        .is_err(),
        "an unknown permission is rejected"
    );
    assert!(
        serde_json::from_str::<NativePushStatus>(r#"{"token":"t","enabled":true}"#).is_err(),
        "missing permission is rejected"
    );
    assert!(
        serde_json::from_str::<NativePushStatus>(r#"{"token":"t","permission":"granted"}"#)
            .is_err(),
        "missing enabled is rejected"
    );
}
