//! Cloud push registration (Android push slice 2): the FCM token type,
//! the register/unregister decision, and the wire call. The decision
//! logic is pure here; [`CloudHandle::push_register`] /
//! [`CloudHandle::push_unregister`] (link.rs) run the HTTP half through
//! the shared CA-pinned [`RelayHttp`](super::relay_http::RelayHttp).

use zeroize::Zeroizing;

/// The token bound: 4096 **chars**, not bytes — relay PR #524 parity.
const MAX_TOKEN_CHARS: usize = 4096;

/// A validated push (FCM) token. Secret material, so the §C pattern:
/// redacted `Debug`, no `Clone`, zeroized on drop — like `Seed` and
/// `SessionToken`.
pub struct PushToken(Zeroizing<String>);

impl PushToken {
    /// Validate once, at the boundary: non-empty, not blank, no control
    /// chars, `<= 4096` chars. Everything else is a token — no charset
    /// filter, nothing trimmed (the token stays verbatim).
    pub fn parse(s: &str) -> Result<PushToken, String> {
        if s.trim().is_empty() {
            return Err("push token is empty or blank".into());
        }
        if s.chars().any(char::is_control) {
            return Err("push token contains control characters".into());
        }
        if s.chars().count() > MAX_TOKEN_CHARS {
            return Err(format!("push token exceeds {MAX_TOKEN_CHARS} chars"));
        }
        Ok(PushToken(Zeroizing::from(s.to_string())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for PushToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PushToken(***)")
    }
}

/// What to tell the relay about this device's token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOp {
    Register,
    Unregister,
}

/// The whole decision, derived from live inputs — there is no pending
/// state and no queue anywhere. Inactive or tokenless ⇒ nothing to do;
/// active + token + enabled + granted ⇒ `Register`; active + token +
/// otherwise ⇒ `Unregister`.
pub fn push_op(
    cloud_active: bool,
    enabled: bool,
    permission_granted: bool,
    token: Option<&PushToken>,
) -> Option<PushOp> {
    if !cloud_active || token.is_none() {
        return None;
    }
    Some(if enabled && permission_granted {
        PushOp::Register
    } else {
        PushOp::Unregister
    })
}
