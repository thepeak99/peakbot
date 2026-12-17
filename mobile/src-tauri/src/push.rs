//! Android native push bridge (slice 3). Kotlin owns the FCM token, the
//! enabled preference and the OS permission; Rust receives a private native
//! DTO and exposes only the sanitized `PushStatus` to the web UI.

use serde::{Deserialize, Serialize};

/// The OS notification permission state, matching the Kotlin wire values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Granted,
    Denied,
    Prompt,
}

/// The JS-facing sanitized status: enabled + permission only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PushStatus {
    pub enabled: bool,
    pub permission: Permission,
}

/// The native `getStatus`/`setEnabled` wire shape. The token is private and
/// redacted from Debug; it never crosses to JS.
#[derive(Deserialize)]
pub struct NativePushStatus {
    #[serde(default)]
    token: Option<String>,
    enabled: bool,
    permission: Permission,
}

impl NativePushStatus {
    #[cfg(target_os = "android")]
    fn status(&self) -> PushStatus {
        PushStatus {
            enabled: self.enabled,
            permission: self.permission,
        }
    }

    #[cfg(target_os = "android")]
    fn token(&self) -> Option<&str> {
        self.token.as_deref().filter(|t| !t.is_empty())
    }
}

impl std::fmt::Debug for NativePushStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativePushStatus")
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("enabled", &self.enabled)
            .field("permission", &self.permission)
            .finish()
    }
}

#[tauri::command]
pub async fn push_status(app: tauri::AppHandle) -> Result<PushStatus, String> {
    #[cfg(target_os = "android")]
    {
        let native = call_native(&app, "getStatus", serde_json::json!({})).await?;
        let status = native.status();
        trigger_sync(&app, native);
        Ok(status)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err("push is only available on Android".to_string())
    }
}

#[tauri::command]
pub async fn push_set_enabled(app: tauri::AppHandle, enabled: bool) -> Result<PushStatus, String> {
    #[cfg(target_os = "android")]
    {
        if enabled {
            let current = call_native(&app, "getStatus", serde_json::json!({})).await?;
            if current.permission != Permission::Granted {
                let asked = call_native(&app, "requestPermission", serde_json::json!({})).await?;
                if asked.permission != Permission::Granted {
                    let native =
                        call_native(&app, "setEnabled", serde_json::json!({ "enabled": false }))
                            .await?;
                    let status = native.status();
                    trigger_sync(&app, native);
                    return Ok(status);
                }
            }
        }
        let native = call_native(
            &app,
            "setEnabled",
            serde_json::json!({ "enabled": enabled }),
        )
        .await?;
        let status = native.status();
        trigger_sync(&app, native);
        Ok(status)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, enabled);
        Err("push is only available on Android".to_string())
    }
}

#[cfg(target_os = "android")]
use peakbot::cloud::CloudState;
#[cfg(target_os = "android")]
use tauri::Manager;
#[cfg(target_os = "android")]
use tauri::Runtime;
#[cfg(target_os = "android")]
use tauri::plugin::{Builder, PluginHandle, TauriPlugin};
#[cfg(target_os = "android")]
use tauri_plugin_log::log;

#[cfg(target_os = "android")]
struct PushBridge<R: Runtime> {
    handle: PluginHandle<R>,
    cloud_watch: std::sync::Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
}

/// The inline plugin registers the Kotlin `PushPlugin` and exposes no
/// plugin-level JS surface of its own — the two app commands are the only
/// IPC entry points.
#[cfg(target_os = "android")]
pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("push")
        .setup(|app, api| {
            let handle = api.register_android_plugin("sh.shifu.mobile", "PushPlugin")?;
            app.manage(PushBridge {
                handle,
                cloud_watch: std::sync::Mutex::new(None),
            });
            Ok(())
        })
        .build()
}

#[cfg(target_os = "android")]
async fn call_native(
    app: &tauri::AppHandle,
    command: &str,
    payload: serde_json::Value,
) -> Result<NativePushStatus, String> {
    let bridge = app.state::<PushBridge<tauri::Wry>>();
    bridge
        .handle
        .run_mobile_plugin_async::<NativePushStatus>(command, payload)
        .await
        .map_err(|e| format!("native {command} failed: {e}"))
}

#[cfg(target_os = "android")]
fn trigger_sync(app: &tauri::AppHandle, native: NativePushStatus) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move { sync_native(app, native).await });
}

#[cfg(target_os = "android")]
async fn sync_native(app: tauri::AppHandle, native: NativePushStatus) {
    let Some(core) = app.state::<crate::local::Local>().core() else {
        log::info!("push sync skipped: local core not running");
        return;
    };
    let enabled = native.enabled;
    let permission_granted = native.permission == Permission::Granted;
    let token = match native.token() {
        Some(raw) => match peakbot::cloud::push::PushToken::parse(raw) {
            Ok(token) => Some(token),
            Err(e) => {
                log::warn!("push token rejected: {e}");
                None
            }
        },
        None => None,
    };
    core.push_sync(token.as_ref(), enabled, permission_granted)
        .await;
}

/// Refresh the native status and reconcile with the running core. Used by
/// foreground/resume triggers.
pub fn push_sync_trigger(app: &tauri::AppHandle) {
    #[cfg(target_os = "android")]
    {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            match call_native(&app, "getStatus", serde_json::json!({})).await {
                Ok(native) => sync_native(app, native).await,
                Err(e) => log::warn!("push status refresh failed: {e}"),
            }
        });
    }
    #[cfg(not(target_os = "android"))]
    let _ = app;
}

/// Launch / core-restart lifecycle: reconcile once now and watch the core's
/// cloud state for the transition to Active.
pub fn push_sync_lifecycle(app: &tauri::AppHandle) {
    #[cfg(target_os = "android")]
    {
        push_sync_trigger(app);
        start_cloud_watch(app);
    }
    #[cfg(not(target_os = "android"))]
    let _ = app;
}

#[cfg(target_os = "android")]
fn start_cloud_watch(app: &tauri::AppHandle) {
    let Some(core) = app.state::<crate::local::Local>().core() else {
        return;
    };
    let Some(mut state) = core.cloud_state() else {
        return;
    };
    let handle = app.clone();
    let watch = tauri::async_runtime::spawn(async move {
        loop {
            if state.changed().await.is_err() {
                break;
            }
            if matches!(*state.borrow(), CloudState::Active { .. }) {
                push_sync_trigger(&handle);
            }
        }
    });
    let bridge = app.state::<PushBridge<tauri::Wry>>();
    let mut slot = bridge.cloud_watch.lock().expect("push watcher lock");
    if let Some(old) = slot.replace(watch) {
        old.abort();
    }
}
