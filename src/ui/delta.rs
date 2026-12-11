//! Delta-sync primitives for the shared conversation cache.
//!
//! The client caches an authoritative prefix and sends
//! `since { n, timestamp, epoch }` on attach. `n` is the prefix length, the
//! timestamp is the exact raw wire string of message `n-1` (never parsed —
//! identical instants can serialise differently), and `epoch` is the durable
//! lineage token. Everything here validates that claim against the projected
//! history the server actually sends; trust nothing downstream.

#[cfg(test)]
use crate::conversation::Conversation;
use crate::ui::app_state::ChatMessage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How many newly applied authoritative rows move the client's anchor.
/// Mirrored by `web/src/deltaSync.ts` (`ANCHOR_EVERY`) — the client owns the
/// cadence; the server only validates the resulting `sync_anchor`.
#[cfg(test)]
pub(crate) const REBASE_EVERY: usize = 10;

/// A cursor as it travels on the wire. `n` is a prefix length (>= 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachCursor {
    pub n: usize,
    pub timestamp: String,
    pub epoch: u64,
}

/// Parse a cursor leniently: any malformed shape is `None`, never an error.
/// This is what lets a bad `since` ride an `attach` without failing the frame.
pub(crate) fn parse_cursor_value(value: &Value) -> Option<AttachCursor> {
    let object = value.as_object()?;
    let n = usize::try_from(object.get("n")?.as_u64()?).ok()?;
    if n == 0 {
        return None;
    }
    let timestamp = object.get("timestamp")?.as_str()?.to_string();
    let epoch = object.get("epoch")?.as_u64()?;
    if epoch > crate::conversation::MAX_JS_SAFE_EPOCH {
        return None;
    }
    Some(AttachCursor {
        n,
        timestamp,
        epoch,
    })
}

/// Why a cursor was refused — a stable, loggable reason (never the message
/// bodies; the timestamp itself may stay out of the log line).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// `n == 0` or `n` past the end of the history: not a prefix.
    Prefix,
    /// The cursor belongs to a different `history_epoch`.
    Epoch,
    /// The raw timestamp at `n - 1` differs byte-for-byte.
    Timestamp,
}

impl RejectReason {
    /// Stable string for log lines.
    pub fn as_str(self) -> &'static str {
        match self {
            RejectReason::Prefix => "prefix",
            RejectReason::Epoch => "epoch",
            RejectReason::Timestamp => "timestamp",
        }
    }
}

/// Accept `cursor` iff it is exactly a prefix of `messages` and belongs to
/// `epoch`. Returns the prefix length so callers cannot accidentally use a
/// partially validated cursor.
pub(crate) fn validate_cursor(
    cursor: &AttachCursor,
    messages: &[ChatMessage],
    epoch: u64,
) -> Result<usize, RejectReason> {
    if cursor.n == 0 || cursor.n > messages.len() {
        return Err(RejectReason::Prefix);
    }
    if cursor.epoch != epoch {
        return Err(RejectReason::Epoch);
    }
    let timestamp = serde_json::to_value(messages[cursor.n - 1].timestamp)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string));
    if timestamp.as_deref() != Some(cursor.timestamp.as_str()) {
        return Err(RejectReason::Timestamp);
    }
    Ok(cursor.n)
}

/// The authoritative suffix from `n`; beyond the end is an empty tail (never
/// a panic), because the caller has already established that `n` is a prefix.
pub(crate) fn slice_from_messages(messages: &[ChatMessage], n: usize) -> Vec<ChatMessage> {
    messages
        .get(n..)
        .map(<[ChatMessage]>::to_vec)
        .unwrap_or_default()
}

/// True on every non-zero multiple of `every` newly applied rows.
#[cfg(test)]
pub(crate) fn should_rebase(applied: usize, every: usize) -> bool {
    every > 0 && applied > 0 && applied.is_multiple_of(every)
}

/// Test seam for the Conversation-shaped lineage contract. Production
/// validates against the projected `AppState` rows, which is exactly what
/// this projects first.
#[cfg(test)]
pub(crate) fn validate_cursor_for_conversation(
    cursor: &AttachCursor,
    conv: &Conversation,
) -> Option<usize> {
    let messages = crate::ui::app_state::chat_messages_from_conversation(conv);
    validate_cursor(cursor, &messages, conv.history_epoch).ok()
}

/// Test seam: the projected authoritative suffix of a conversation.
#[cfg(test)]
pub(crate) fn slice_from_conversation(conv: &Conversation, n: usize) -> Vec<ChatMessage> {
    let messages = crate::ui::app_state::chat_messages_from_conversation(conv);
    slice_from_messages(&messages, n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::app_state::ChatMessage;
    use chrono::{DateTime, Local};

    /// Fixture row with a deterministic timestamp (the machine's `Local`
    /// offset is whatever the test host has — every expected string is
    /// derived from the serialised value, never a literal).
    fn chat_msg(content: &str, ts: &str) -> ChatMessage {
        let mut m = ChatMessage::user(content.into());
        m.timestamp = DateTime::parse_from_rfc3339(ts)
            .expect("fixture timestamp")
            .with_timezone(&Local);
        m
    }

    /// The exact raw wire string `validate_cursor` compares against.
    fn raw_ts(m: &ChatMessage) -> String {
        serde_json::to_value(m.timestamp)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .expect("timestamp serialises to a string")
    }

    /// R6: validation is typed — `Ok(n)` on an exact prefix, and a named
    /// `RejectReason` (Prefix / Epoch / Timestamp) on every rejection, so
    /// callers can log WHY a cursor was refused instead of a bare `None`.
    #[test]
    fn validate_cursor_returns_ok_with_the_validated_prefix_length() {
        let msgs = vec![
            chat_msg("a", "2026-01-01T00:00:00+00:00"),
            chat_msg("b", "2026-01-02T00:00:00+00:00"),
        ];
        let cursor = AttachCursor {
            n: 2,
            timestamp: raw_ts(&msgs[1]),
            epoch: 7,
        };
        assert_eq!(validate_cursor(&cursor, &msgs, 7), Ok(2));
        // A mid-point prefix validates too, and reports ITS length.
        let mid = AttachCursor {
            n: 1,
            timestamp: raw_ts(&msgs[0]),
            epoch: 7,
        };
        assert_eq!(validate_cursor(&mid, &msgs, 7), Ok(1));
    }

    #[test]
    fn validate_cursor_rejects_with_named_prefix_epoch_and_timestamp_reasons() {
        let msgs = vec![chat_msg("a", "2026-01-01T00:00:00+00:00")];
        // n beyond the history is not a prefix — and neither is n == 0.
        assert_eq!(
            validate_cursor(
                &AttachCursor {
                    n: 5,
                    timestamp: raw_ts(&msgs[0]),
                    epoch: 7
                },
                &msgs,
                7
            ),
            Err(RejectReason::Prefix),
            "n past the end is a prefix violation"
        );
        assert_eq!(
            validate_cursor(
                &AttachCursor {
                    n: 0,
                    timestamp: raw_ts(&msgs[0]),
                    epoch: 7
                },
                &msgs,
                7
            ),
            Err(RejectReason::Prefix),
            "n == 0 forms no prefix"
        );
        // Wrong lineage token.
        assert_eq!(
            validate_cursor(
                &AttachCursor {
                    n: 1,
                    timestamp: raw_ts(&msgs[0]),
                    epoch: 8
                },
                &msgs,
                7
            ),
            Err(RejectReason::Epoch),
            "an epoch mismatch is an Epoch rejection"
        );
        // Byte-exact string compare: a "0"-drifted twin of the same instant.
        let drifted = AttachCursor {
            n: 1,
            timestamp: format!("{}0", raw_ts(&msgs[0])),
            epoch: 7,
        };
        assert_eq!(
            validate_cursor(&drifted, &msgs, 7),
            Err(RejectReason::Timestamp),
            "a byte-different timestamp string is a Timestamp rejection"
        );
    }
}
