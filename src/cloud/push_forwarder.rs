//! Turn-end push forwarder: exactly ONE detached sequential consumer that
//! turns every real turn end into one bounded empty-body `POST /push/notify`.
//!
//! The event itself never crosses the boundary — `push_notify()` takes no
//! argument, so only the turn end's *timing* reaches the relay (privacy).
//! Sequential by construction: no per-event tasks, no queue, no replay; the
//! only buffering is the existing capacity-64 broadcast. Spawned by
//! `boot::spawn_push_forwarder`, which gates on `general.cloud.push`.

use super::link::{CloudError, CloudHandle};
use crate::notify::TurnEnd;
use tokio::sync::broadcast;

/// The consumer loop — one task for the process's lifetime (or until the
/// channel closes). A request failure is logged and the loop CONTINUES: a
/// failing relay never stops later turn ends and never touches the turn.
pub async fn run(handle: CloudHandle, mut rx: broadcast::Receiver<TurnEnd>) {
    loop {
        match rx.recv().await {
            Ok(_) => match handle.push_notify().await {
                Ok(()) => {}
                // Expected while not Active (logged out / pending / never
                // joined): the ping is simply skipped, not an alarm.
                Err(e @ CloudError::NotActive(_)) | Err(e @ CloudError::Disabled) => {
                    tracing::debug!(error = %e, "push notify skipped — not Active");
                }
                Err(e) => tracing::warn!(error = %e, "push notify failed"),
            },
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::debug!(lagged = n, "push forwarder lagged — dropped events");
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}
