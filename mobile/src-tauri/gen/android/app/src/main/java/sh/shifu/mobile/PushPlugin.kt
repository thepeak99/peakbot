package sh.shifu.mobile

import android.Manifest
import android.app.Activity
import android.content.Context
import android.os.Build
import app.tauri.PermissionState
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

private const val PUSH_PERMISSION_ALIAS = "notifications"

@InvokeArg
class SetEnabledArgs {
  var enabled: Boolean = false
}

@TauriPlugin(
  permissions = [
    Permission(strings = [Manifest.permission.POST_NOTIFICATIONS], alias = PUSH_PERMISSION_ALIAS)
  ]
)
class PushPlugin(private val activity: Activity) : Plugin(activity) {
  private var pendingEnable: Boolean? = null

  private fun prefs() = activity.getSharedPreferences("peakbot_push", Context.MODE_PRIVATE)

  private fun permission(): String {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
      return "granted"
    }
    return when (getPermissionState(PUSH_PERMISSION_ALIAS)) {
      PermissionState.GRANTED -> "granted"
      PermissionState.DENIED, PermissionState.PROMPT_WITH_RATIONALE -> "denied"
      else -> "prompt"
    }
  }

  private fun status(): JSObject {
    val obj = JSObject()
    obj.put("token", prefs().getString("fcm_token", "") ?: "")
    obj.put("enabled", prefs().getBoolean("enabled", false))
    obj.put("permission", permission())
    return obj
  }

  private fun setEnabledPreference(value: Boolean) {
    prefs().edit().putBoolean("enabled", value).apply()
  }

  @Command
  fun getStatus(invoke: Invoke) {
    invoke.resolve(status())
  }

  @Command
  fun requestPermission(invoke: Invoke) {
    pendingEnable = null
    if (permission() == "granted") {
      invoke.resolve(status())
      return
    }
    requestPermissionForAlias(PUSH_PERMISSION_ALIAS, invoke, "permissionCallback")
  }

  @Command
  fun setEnabled(invoke: Invoke) {
    val args = invoke.parseArgs(SetEnabledArgs::class.java)
    if (!args.enabled) {
      pendingEnable = null
      setEnabledPreference(false)
      invoke.resolve(status())
      return
    }
    if (permission() == "granted") {
      setEnabledPreference(true)
      invoke.resolve(status())
      return
    }
    pendingEnable = true
    requestPermissionForAlias(PUSH_PERMISSION_ALIAS, invoke, "permissionCallback")
  }

  @PermissionCallback
  fun permissionCallback(invoke: Invoke) {
    val want = pendingEnable
    pendingEnable = null
    if (want != null) {
      setEnabledPreference(want && permission() == "granted")
    }
    invoke.resolve(status())
  }
}
