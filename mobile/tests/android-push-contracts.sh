#!/bin/sh
#
# android-push-contracts.sh — static + fixture contract tests for the
# production Android native FCM bridge (Android push slice 3).
#
# Written BEFORE the implementation: expect RED until the developer lands
#   - AndroidManifest.xml: POST_NOTIFICATIONS, the non-exported
#     PeakBotMessagingService with com.google.firebase.MESSAGING_EVENT,
#     the default-channel metadata (peakbot_push) + default notification
#     icon, a monochrome notification drawable, allowBackup="false", no
#     foregroundServiceType, no click_action route (tap = default launcher)
#   - gradle: the com.google.gms.google-services plugin on :app (version
#     declared in the root buildscript or settings), Firebase BoM 35.3.0 +
#     firebase-messaging 26.0.3 pinned, AGP still 9.3.1, no flavors, no
#     applicationIdSuffix, package sh.shifu.mobile unchanged
#   - PeakBotMessagingService.kt: extends FirebaseMessagingService,
#     onNewToken persists the token to the app-private SharedPreferences
#     `peakbot_push` (key `fcm_token`) even if the process is killed,
#     onMessageReceived deliberately posts NO tray notification (no
#     NotificationManager/notify anywhere in the file), no exact-convo
#     extras routing
#   - the peakbot_push channel (IMPORTANCE_DEFAULT, sound null, vibration
#     off) created in BOTH MainActivity and the service
#   - the Rust bridge mobile/src-tauri/src/push.rs (push_plugin.rs must be
#     ABSENT): the inline plugin "push" registering the Kotlin plugin
#     sh.shifu.mobile/PushPlugin, a private PluginHandle calling
#     run_mobile_plugin(_async) with getStatus/requestPermission/setEnabled,
#     no plugin invoke_handler and no generate_handler! in push.rs, and
#     EXACTLY two app commands push_status/push_set_enabled (the native
#     method names are NOT commands); the sanitized PushStatus carries
#     enabled+permission and NO token field (the native DTO may hold it
#     privately)
#   - the Kotlin gen/android/.../PushPlugin.kt: @TauriPlugin
#     PushPlugin(activity): Plugin(activity), exactly three @Command methods
#     with literal camelCase getStatus/requestPermission/setEnabled
#     (@PermissionCallback is not a command), peakbot_push prefs keys
#     fcm_token/enabled, no Bearer/relay-URL/upload logic
#   - capabilities/loopback.json: the four barcode grants + EXACTLY the two
#     new app-command grants allow-push-status/allow-push-set-enabled; no
#     `push:` plugin grant anywhere (JS gets nothing direct)
#   - mobile/src-tauri/build.rs: the AppManifest commands are exactly
#     push_status/push_set_enabled and there is no InlinedPlugin; lib.rs
#     carries mod push + the cfg-gated push::init + a generate_handler list
#     with exactly those two commands
#   - gen/android/.gitignore: app/google-services.json ignored + untracked;
#     no service-account JSON or private_key content tracked anywhere under
#     mobile/, scripts/, .gitea/
#   - build-android.sh: write_google_services() (locked name, see below)
#   - Makefile mobile-android + .gitea/workflows/mobile.yml + release.yml
#     pass GOOGLE_SERVICES_JSON_B64; ci.yml and ios.yml must NOT (the
#     secret is scoped to the Android mobile jobs only)
#   - smoke-android.sh: live POST_NOTIFICATIONS + peakbot_push channel
#     assertions on the built APK
#
# BEHAVIOURAL FAKES (the GOOGLE_SERVICES_JSON_B64 decode/cleanup/missing
# tests — synthetic fixtures only, no Android build, no real credentials):
#   write_google_services() — LOCKED INTERFACE: build-android.sh must
#     define a shell function of exactly that name which
#       * reads  $secrets_dir/GOOGLE_SERVICES_JSON_B64,
#       * writes $root/mobile/src-tauri/gen/android/app/google-services.json
#         with mode 600,
#       * removes that file it decoded on EXIT — including a failing exit
#         (the function owns the EXIT trap, so the extracted body is
#         self-contained),
#       * a manually placed file (no secret, target already present) is
#         kept, not removed,
#       * no secret AND no manual file ⇒ non-zero exit with the expected
#         target path in the output ("fails loudly").
#     The suite extracts the function body by name (sed range to the first
#     `^}`), evals it in a fresh `sh` with $secrets_dir/$root pointed at a
#     mktemp fixture tree, then evaluates the test body in the SAME shell
#     so the EXIT trap fires on the way out. A missing function fails every
#     behavioural check by name.
#   Fixtures: $D/secrets/GOOGLE_SERVICES_JSON_B64 holds base64 of a
#     synthetic {"project_info":{"project_id":"synthetic-push"}} — never a
#     real google-services file.
#
#   - PASS B locks (RED until the implementation lands): the one
#     reconciliation seam `LocalCore::push_sync` exists (src/embed.rs) and
#     the bridge (push.rs) triggers syncs through it; launch/foreground
#     glue (local.rs or lib.rs) reaches it; a CloudState watcher on the
#     sync path implements the cloud-becoming-Active trigger; a
#     Mutex/Semaphore on the sync path serializes overlapping syncs (no
#     pending queue). Behaviour lives in tests/cloud_push_sync_tests.rs,
#     mobile/src-tauri/tests/push_status.rs and the vitest push files.
#   - the secret scan excludes THIS file (its own grep pattern contains
#     the marker) — every other tracked file under mobile/ + scripts/ is
#     still scanned.
#
# Runs NO docker, NO cargo, NO network, NO gradle: file greps + git index
# queries + the fixture shell harness above. Requires: sh, git, base64,
# sed, stat (GNU), standard coreutils.
#
# Run:  sh mobile/tests/android-push-contracts.sh   (from the repo root,
#       or anywhere — invoked from mobile/tests/contracts.sh, the single
#       CI entry point)
# Exit: 0 when every check passes (GREEN); 1 with a failing-check list
#       otherwise (RED — each failure names the missing implementation piece).

set -u

script_dir=$(cd "$(dirname "$0")" >/dev/null 2>&1 && pwd)
root=$(cd "$script_dir/../.." >/dev/null 2>&1 && pwd)

GEN="$root/mobile/src-tauri/gen/android"
MANIFEST="$GEN/app/src/main/AndroidManifest.xml"
APP_GRADLE="$GEN/app/build.gradle.kts"
ROOT_GRADLE="$GEN/build.gradle.kts"
SETTINGS_GRADLE="$GEN/settings.gradle"
JAVA_DIR="$GEN/app/src/main/java/sh/shifu/mobile"
SVC_KT="$JAVA_DIR/PeakBotMessagingService.kt"
MAIN_KT="$JAVA_DIR/MainActivity.kt"
RES_DIR="$GEN/app/src/main/res"
PUSH_RS="$root/mobile/src-tauri/src/push.rs"
PUSH_PLUGIN_RS="$root/mobile/src-tauri/src/push_plugin.rs"
PUSH_KT="$JAVA_DIR/PushPlugin.kt"
MOBILE_BUILD_RS="$root/mobile/src-tauri/build.rs"
MOBILE_LIB_RS="$root/mobile/src-tauri/src/lib.rs"
CAPS_DIR="$root/mobile/src-tauri/capabilities"
LOOPBACK="$CAPS_DIR/loopback.json"
GS_REL="mobile/src-tauri/gen/android/app/google-services.json"
BA="$root/mobile/scripts/build-android.sh"
SA="$root/mobile/scripts/smoke-android.sh"
MK="$root/Makefile"
CI="$root/.gitea/workflows/ci.yml"
IOSWF="$root/.gitea/workflows/ios.yml"
MOBILEWF="$root/.gitea/workflows/mobile.yml"
RELEASEWF="$root/.gitea/workflows/release.yml"

PASS=0
FAIL=0
FAILED=""

ok()  { PASS=$((PASS+1)); echo "✅ $1"; }
bad() { FAIL=$((FAIL+1)); FAILED="${FAILED}  - $1\n"; echo "❌ $1"; }

# grep_ok <name> <fixed-string> <file>
grep_ok() {
    if grep -qF -- "$2" "$3" 2>/dev/null; then ok "$1"; else bad "$1 (missing: $2 in $3)"; fi
}

# grep_bad <name> <fixed-string> <file...> — passes when the string is
# ABSENT from every file.
grep_bad() {
    name=$1; str=$2; shift 2
    if grep -qF -- "$str" "$@" 2>/dev/null; then bad "$name (forbidden: $str in $*)"; else ok "$name"; fi
}

# grep_ok_live <name> <fixed-string> <file> — passes only when the string
# occurs on a NON-COMMENT line (a header comment must not satisfy the lock).
grep_ok_live() {
    if grep -v '^[[:space:]]*#' "$3" 2>/dev/null | grep -qF -- "$2"; then ok "$1"; else bad "$1 (missing live: $2 in $3)"; fi
}

# grep_ok_any <name> <file> <string> [string...] — passes when ANY string
# occurs in <file> (spelling-tolerant locks: the file must be the 2nd arg).
grep_ok_any() {
    name=$1; file=$2; shift 2
    for s in "$@"; do
        if grep -qF -- "$s" "$file" 2>/dev/null; then ok "$name"; return; fi
    done
    bad "$name (missing any of: $* in $file)"
}

# ── AndroidManifest.xml — push surface ───────────────────────────────────

grep_ok "manifest: declares POST_NOTIFICATIONS" \
    'android.permission.POST_NOTIFICATIONS' "$MANIFEST"
grep_ok "manifest: declares PeakBotMessagingService" \
    'PeakBotMessagingService' "$MANIFEST"

# The service block: non-exported + MESSAGING_EVENT intent filter.
svc_block=$(sed -n '/<service/,/<\/service>/p' "$MANIFEST" 2>/dev/null)
if [ -n "$svc_block" ]; then
    if printf '%s\n' "$svc_block" | grep -qF 'android:exported="false"'; then
        ok "manifest: service is non-exported"
    else
        bad 'manifest: service is non-exported (no android:exported="false" in the <service> block)'
    fi
    if printf '%s\n' "$svc_block" | grep -qF 'com.google.firebase.MESSAGING_EVENT'; then
        ok "manifest: service binds com.google.firebase.MESSAGING_EVENT"
    else
        bad "manifest: service binds com.google.firebase.MESSAGING_EVENT (absent from the <service> block)"
    fi
else
    bad "manifest: service is non-exported (no <service> block in $MANIFEST)"
    bad "manifest: service binds com.google.firebase.MESSAGING_EVENT (no <service> block in $MANIFEST)"
fi

# Default notification channel metadata + icon; the tap goes to the default
# launcher — no click_action / exact-convo route anywhere.
grep_ok "manifest: default_notification_channel_id metadata" \
    'com.google.firebase.messaging.default_notification_channel_id' "$MANIFEST"
grep_ok "manifest: default channel id is peakbot_push" 'peakbot_push' "$MANIFEST"
grep_ok "manifest: default_notification_icon metadata" \
    'com.google.firebase.messaging.default_notification_icon' "$MANIFEST"
grep_bad "manifest: no click_action route (tap = default launcher)" \
    'click_action' "$MANIFEST"
# No foreground service: FCM delivery is a plain (non-exported) service.
grep_bad "manifest: no foregroundServiceType" 'foregroundServiceType' "$MANIFEST"
# The token/config must not ride along in a cloud backup.
grep_ok 'manifest: allowBackup="false"' 'android:allowBackup="false"' "$MANIFEST"
# The default notification icon is monochrome (themed by the system).
if grep -rl '<monochrome' "$RES_DIR" >/dev/null 2>&1; then
    ok "manifest: a monochrome notification drawable exists under res/"
else
    bad "manifest: a monochrome notification drawable exists under res/ (no <monochrome> layer found)"
fi

# ── gradle — google-services plugin, pins, no flavors ────────────────────

grep_ok "gradle: :app applies the google-services plugin" \
    'id("com.google.gms.google-services")' "$APP_GRADLE"
# The plugin version is declared once (root buildscript classpath or a
# settings pluginManagement entry) — never per-module without a version.
if grep -qF 'com.google.gms:google-services' "$ROOT_GRADLE" "$SETTINGS_GRADLE" 2>/dev/null; then
    ok "gradle: google-services plugin version declared (root buildscript or settings)"
else
    bad "gradle: google-services plugin version declared (no com.google.gms:google-services classpath in $ROOT_GRADLE / $SETTINGS_GRADLE)"
fi
# Compatibility guard: the repo's actual AGP (verified in source) stays.
grep_ok "gradle: AGP stays com.android.tools.build:gradle:9.3.1" \
    'com.android.tools.build:gradle:9.3.1' "$ROOT_GRADLE"
# Locked pins.
grep_ok "gradle: Firebase BoM pinned 35.3.0" \
    'platform("com.google.firebase:firebase-bom:35.3.0")' "$APP_GRADLE"
grep_ok "gradle: firebase-messaging pinned 26.0.3" \
    'com.google.firebase:firebase-messaging:26.0.3' "$APP_GRADLE"
# No flavors / debug suffix / FGS build type: the locked design has none.
grep_bad "gradle: no productFlavors" 'productFlavors' "$APP_GRADLE"
grep_bad "gradle: no flavorDimensions" 'flavorDimensions' "$APP_GRADLE"
grep_bad "gradle: no applicationIdSuffix (package stays sh.shifu.mobile)" \
    'applicationIdSuffix' "$APP_GRADLE"
grep_ok "gradle: applicationId stays sh.shifu.mobile" \
    'applicationId = "sh.shifu.mobile"' "$APP_GRADLE"

# ── Kotlin — FCM token + enabled preference ownership ────────────────────

if [ -f "$SVC_KT" ]; then
    ok "service: PeakBotMessagingService.kt exists"
else
    bad "service: PeakBotMessagingService.kt exists ($SVC_KT missing)"
fi
if [ -f "$SVC_KT" ]; then
    grep_ok "service: extends FirebaseMessagingService" \
        'FirebaseMessagingService' "$SVC_KT"
    # onNewToken persists to the app-private SharedPreferences `peakbot_push`
    # (key `fcm_token`) — putString + an apply()/commit() flush, so the token
    # survives even if the process is killed.
    grep_ok "service: defines onNewToken" 'onNewToken' "$SVC_KT"
    grep_ok "service: persists under the fcm_token key" 'fcm_token' "$SVC_KT"
    grep_ok "service: writes the token with putString" 'putString' "$SVC_KT"
    grep_ok_any "service: flushes the preference (apply or commit)" \
        "$SVC_KT" 'apply()' 'commit()'
    grep_ok "service: uses the peakbot_push preferences file" \
        'peakbot_push' "$SVC_KT"
    # onMessageReceived deliberately posts NO tray notification
    # (foreground suppression): no NotificationManager, no notify(), and no
    # exact-convo extras routing in the whole file.
    grep_ok "service: defines onMessageReceived (deliberate no-op)" \
        'onMessageReceived' "$SVC_KT"
    grep_bad "service: no tray notification (no NotificationManager)" \
        'NotificationManager' "$SVC_KT"
    grep_bad "service: no notify() call" 'notify(' "$SVC_KT"
    grep_bad "service: no exact-convo extras route" 'convo' "$SVC_KT"
fi

# The `enabled` preference is device-local state owned by native Kotlin —
# the key must exist somewhere under gen/android (the plugin's Android side
# writes it; the service/plugin reads it).
if find "$GEN" -name '*.kt' -exec grep -l '"enabled"' {} + 2>/dev/null | grep -q .; then
    ok "kotlin: the \"enabled\" preference key is owned natively (a .kt under gen/android)"
else
    bad 'kotlin: the "enabled" preference key is owned natively (no .kt under gen/android contains "enabled")'
fi

# The peakbot_push channel: IMPORTANCE_DEFAULT, sound null, vibration off —
# created in BOTH MainActivity and the service.
check_channel() {
    label=$1; f=$2
    if [ ! -f "$f" ]; then
        bad "channel: $label creates the peakbot_push channel ($f missing)"
        bad "channel: $label uses IMPORTANCE_DEFAULT ($f missing)"
        bad "channel: $label calls createNotificationChannel ($f missing)"
        bad "channel: $label sets sound null ($f missing)"
        bad "channel: $label turns vibration off ($f missing)"
        return
    fi
    grep_ok "channel: $label creates the peakbot_push channel" 'peakbot_push' "$f"
    grep_ok "channel: $label uses IMPORTANCE_DEFAULT" 'IMPORTANCE_DEFAULT' "$f"
    grep_ok "channel: $label calls createNotificationChannel" 'createNotificationChannel' "$f"
    grep_ok "channel: $label sets sound null" 'setSound(null' "$f"
    grep_ok_any "channel: $label turns vibration off" \
        "$f" 'enableVibration(false)' 'setVibrationEnabled(false)'
}
check_channel "the service" "$SVC_KT"
check_channel "MainActivity" "$MAIN_KT"

# ── PushPlugin.kt — the Kotlin side: three commands, no network ──────────

if [ -f "$PUSH_KT" ]; then
    ok "push-plugin: PushPlugin.kt exists"
else
    bad "push-plugin: PushPlugin.kt exists ($PUSH_KT missing)"
fi
if [ -f "$PUSH_KT" ]; then
    # @TauriPlugin class PushPlugin(activity): Plugin(activity)
    grep_ok "push-plugin.kt: @TauriPlugin annotation" '@TauriPlugin' "$PUSH_KT"
    grep_ok "push-plugin.kt: class PushPlugin" 'class PushPlugin' "$PUSH_KT"
    grep_ok "push-plugin.kt: extends Plugin" ': Plugin' "$PUSH_KT"
    grep_ok "push-plugin.kt: takes the activity" 'activity' "$PUSH_KT"
    # EXACTLY three @Command methods — @PermissionCallback is a callback,
    # NOT a command: a fourth @Command (e.g. a token/notification one, or
    # the callback itself) fails this count.
    cmds=$(grep -c '@Command' "$PUSH_KT" 2>/dev/null || true)
    if [ "$cmds" = "3" ]; then
        ok "push-plugin.kt: exactly three @Command methods"
    else
        bad "push-plugin.kt: exactly three @Command methods (found ${cmds:-0} @Command in $PUSH_KT)"
    fi
    # Literal camelCase method names — no snake_case spellings.
    grep_ok "push-plugin.kt: getStatus command" 'fun getStatus' "$PUSH_KT"
    grep_ok "push-plugin.kt: requestPermission command" 'fun requestPermission' "$PUSH_KT"
    grep_ok "push-plugin.kt: setEnabled command" 'fun setEnabled' "$PUSH_KT"
    grep_bad "push-plugin.kt: no snake_case get_status spelling" 'fun get_status' "$PUSH_KT"
    grep_bad "push-plugin.kt: no snake_case request_permission spelling" 'fun request_permission' "$PUSH_KT"
    grep_bad "push-plugin.kt: no snake_case set_enabled spelling" 'fun set_enabled' "$PUSH_KT"
    # The permission callback exists (it is not one of the three commands).
    grep_ok "push-plugin.kt: @PermissionCallback callback" '@PermissionCallback' "$PUSH_KT"
    # The app-private preferences `peakbot_push` — keys `fcm_token`
    # (written by the service) and `enabled` (owned here).
    grep_ok "push-plugin.kt: uses the peakbot_push preferences" 'peakbot_push' "$PUSH_KT"
    grep_ok "push-plugin.kt: reads the fcm_token key" 'fcm_token' "$PUSH_KT"
    grep_ok "push-plugin.kt: reads the enabled key" '"enabled"' "$PUSH_KT"
    # No network/relay logic in the plugin — the Rust side owns the relay
    # calls: no Bearer, no relay URL, no upload.
    grep_bad "push-plugin.kt: no Bearer token logic" 'Bearer' "$PUSH_KT"
    grep_bad "push-plugin.kt: no relay URL" 'http' "$PUSH_KT"
    grep_bad "push-plugin.kt: no upload logic" 'upload' "$PUSH_KT"
fi

# ── push.rs — the Rust bridge: inline plugin + two app commands ──────────

if [ -f "$PUSH_RS" ]; then
    ok "push-bridge: push.rs exists"
else
    bad "push-bridge: push.rs exists ($PUSH_RS missing)"
fi
# The old single-file shape is gone: the bridge lives in push.rs ONLY.
if [ -e "$PUSH_PLUGIN_RS" ]; then
    bad "push-bridge: push_plugin.rs must be ABSENT ($PUSH_PLUGIN_RS exists — move it into push.rs)"
else
    ok "push-bridge: push_plugin.rs is absent"
fi
if [ -f "$PUSH_RS" ]; then
    # The inline plugin, named "push", registering the Kotlin plugin
    # sh.shifu.mobile/PushPlugin and keeping a PRIVATE PluginHandle.
    grep_ok 'push-bridge: inline plugin named "push"' 'Builder::new("push")' "$PUSH_RS"
    grep_ok "push-bridge: register_android_plugin call" 'register_android_plugin' "$PUSH_RS"
    grep_ok "push-bridge: registers the sh.shifu.mobile package" '"sh.shifu.mobile"' "$PUSH_RS"
    grep_ok "push-bridge: registers the PushPlugin class" '"PushPlugin"' "$PUSH_RS"
    grep_ok "push-bridge: private PluginHandle" 'PluginHandle' "$PUSH_RS"
    # The three native calls go through run_mobile_plugin(_async) with the
    # EXACT Kotlin method names.
    grep_ok "push-bridge: calls run_mobile_plugin" 'run_mobile_plugin' "$PUSH_RS"
    grep_ok "push-bridge: native call getStatus" '"getStatus"' "$PUSH_RS"
    grep_ok "push-bridge: native call requestPermission" '"requestPermission"' "$PUSH_RS"
    grep_ok "push-bridge: native call setEnabled" '"setEnabled"' "$PUSH_RS"
    # NO plugin-level IPC: no invoke_handler, no generate_handler! here —
    # JS only ever sees the two app commands below (lib.rs registers them).
    grep_bad "push-bridge: no plugin invoke_handler" 'invoke_handler' "$PUSH_RS"
    grep_bad "push-bridge: no generate_handler! in push.rs" 'generate_handler' "$PUSH_RS"
    # EXACTLY two app commands — push_status and push_set_enabled. The
    # native method names (getStatus/…) are NOT Rust commands: a third
    # #[tauri::command] fails this count.
    cmds=$(grep -c '#\[tauri::command\]' "$PUSH_RS" 2>/dev/null || true)
    if [ "$cmds" = "2" ]; then
        ok "push-bridge: exactly two tauri commands"
    else
        bad "push-bridge: exactly two tauri commands (found ${cmds:-0} #[tauri::command] in $PUSH_RS)"
    fi
    grep_ok "push-bridge: push_status command" 'push_status' "$PUSH_RS"
    grep_ok "push-bridge: push_set_enabled command" 'push_set_enabled' "$PUSH_RS"
    # The sanitized PushStatus (what JS sees): enabled + permission, and
    # NO token field — the token may ride only in a private native DTO.
    ps_block=$(sed -n '/struct PushStatus/,/^}/p' "$PUSH_RS" 2>/dev/null)
    if [ -z "$ps_block" ]; then
        bad "push-bridge: PushStatus struct exists (no 'struct PushStatus' in $PUSH_RS)"
        bad "push-bridge: PushStatus has an enabled field (no struct block)"
        bad "push-bridge: PushStatus has a permission field (no struct block)"
        bad "push-bridge: PushStatus has NO token field (no struct block)"
    else
        if printf '%s\n' "$ps_block" | grep -qF 'enabled'; then
            ok "push-bridge: PushStatus has an enabled field"
        else
            bad "push-bridge: PushStatus has an enabled field"
        fi
        if printf '%s\n' "$ps_block" | grep -qF 'permission'; then
            ok "push-bridge: PushStatus has a permission field"
        else
            bad "push-bridge: PushStatus has a permission field"
        fi
        if printf '%s\n' "$ps_block" | grep -qF 'token'; then
            bad "push-bridge: PushStatus has NO token field (the sanitized shape must not carry it)"
        else
            ok "push-bridge: PushStatus has NO token field"
        fi
    fi
fi

# ── capabilities — six grants, two of them the new push app commands ─────

# loopback.json grants EXACTLY the four barcode grants plus the two new
# app-command grants (allow-push-status / allow-push-set-enabled — the
# AppManifest autogenerates those names from the command names).
for grant in \
    'barcode-scanner:allow-cancel' \
    'barcode-scanner:allow-check-permissions' \
    'barcode-scanner:allow-request-permissions' \
    'barcode-scanner:allow-scan' \
    'allow-push-status' \
    'allow-push-set-enabled'; do
    grep_ok "capabilities: loopback.json grants $grant" "$grant" "$LOOPBACK"
done
# …and nothing else: the standalone string entries are exactly six.
n=$(grep -cE '^[[:space:]]*"[^"]+",?$' "$LOOPBACK" 2>/dev/null || true)
if [ "$n" = "6" ]; then
    ok "capabilities: loopback.json has exactly six grants"
else
    bad "capabilities: loopback.json has exactly six grants (found ${n:-0} string entries — expected the four barcode + two push grants)"
fi
# JS gets only enabled/permission through the two app commands — no
# capability may grant the push plugin anything directly.
if grep -qF 'push:' "$CAPS_DIR"/*.json 2>/dev/null; then
    bad "capabilities: JS gets no push plugin permission (a 'push:' grant exists in $CAPS_DIR)"
else
    ok "capabilities: JS gets no push plugin permission (no 'push:' grant)"
fi

# ── build.rs + lib.rs — manifest commands + handler wiring ───────────────

# The AppManifest declares exactly the two app commands (the ACL
# allow-push-*/deny-push-* permissions are autogenerated from them) and
# no inlined plugin entries — the push plugin registers through lib.rs.
grep_ok "build.rs: AppManifest present" 'AppManifest' "$MOBILE_BUILD_RS"
grep_ok "build.rs: manifest command push_status" 'push_status' "$MOBILE_BUILD_RS"
grep_ok "build.rs: manifest command push_set_enabled" 'push_set_enabled' "$MOBILE_BUILD_RS"
grep_bad "build.rs: no InlinedPlugin entry" 'InlinedPlugin' "$MOBILE_BUILD_RS"

# lib.rs: mod push + the cfg-gated push::init + a generate_handler list
# carrying exactly those two commands.
grep_ok "lib.rs: declares mod push" 'mod push' "$MOBILE_LIB_RS"
# The Kotlin plugin exists on Android only — the registration must sit
# under a cfg gate (the gate line is within 5 lines above push::init).
if grep -B5 -F 'push::init' "$MOBILE_LIB_RS" 2>/dev/null | grep -q 'cfg('; then
    ok "lib.rs: push::init is cfg-gated"
else
    bad "lib.rs: push::init is cfg-gated (no cfg( within 5 lines above the push::init registration in $MOBILE_LIB_RS)"
fi
gh_block=$(sed -n '/generate_handler!/,/]/p' "$MOBILE_LIB_RS" 2>/dev/null)
if [ -z "$gh_block" ]; then
    bad "lib.rs: generate_handler lists push_status (no generate_handler! in $MOBILE_LIB_RS)"
    bad "lib.rs: generate_handler lists push_set_enabled (no generate_handler! in $MOBILE_LIB_RS)"
    bad "lib.rs: generate_handler lists exactly two commands (no generate_handler! in $MOBILE_LIB_RS)"
else
    if printf '%s\n' "$gh_block" | grep -qF 'push_status'; then
        ok "lib.rs: generate_handler lists push_status"
    else
        bad "lib.rs: generate_handler lists push_status"
    fi
    if printf '%s\n' "$gh_block" | grep -qF 'push_set_enabled'; then
        ok "lib.rs: generate_handler lists push_set_enabled"
    else
        bad "lib.rs: generate_handler lists push_set_enabled"
    fi
    # Exactly the two push commands — the command count is additionally
    # locked by the two-#[tauri::command] check on push.rs above.
    n=$(printf '%s\n' "$gh_block" | grep -o 'push::' | wc -l | tr -d ' ')
    if [ "$n" = "2" ]; then
        ok "lib.rs: generate_handler lists exactly the two push commands"
    else
        bad "lib.rs: generate_handler lists exactly the two push commands (found $n 'push::' paths in the generate_handler! block)"
    fi
fi

# ── google-services.json — ignored, untracked, never a real credential ───

cd "$root"
if git check-ignore -q "$GS_REL" 2>/dev/null; then
    ok "gs: $GS_REL is gitignored"
else
    bad "gs: $GS_REL is gitignored (git check-ignore says NOT ignored — add it to gen/android/.gitignore)"
fi
if [ -z "$(git ls-files -- "$GS_REL" 2>/dev/null)" ]; then
    ok "gs: $GS_REL is untracked"
else
    bad "gs: $GS_REL is untracked (it is TRACKED — never commit a google-services file)"
fi
# Accidental service-account / private-key files: scan only the relevant
# paths, by name and by content marker — never reading real credentials.
if [ -n "$(git ls-files -- mobile scripts .gitea Makefile 2>/dev/null | grep -iE 'service[-_]account')" ]; then
    bad "secrets: no service-account file tracked under mobile/, scripts/, .gitea/, Makefile"
else
    ok "secrets: no service-account file tracked under mobile/, scripts/, .gitea/, Makefile"
fi
# The scanner's own pattern contains the marker it scans for — exclude
# THIS file so the check can actually pass; every other tracked file under
# mobile/ and scripts/ is still scanned unchanged.
if git grep -lF '"private_key"' \
        -- mobile scripts ':(exclude)mobile/tests/android-push-contracts.sh' \
        >/dev/null 2>&1; then
    bad "secrets: no private_key content in any tracked file under mobile/ or scripts/"
else
    ok "secrets: no private_key content in any tracked file under mobile/ or scripts/"
fi
cd - >/dev/null 2>&1

# ── build-android.sh — GOOGLE_SERVICES_JSON_B64 decode/cleanup behaviour ─

D=$(mktemp -d)
trap 'rm -rf "$D"' EXIT
mkdir -p "$D/secrets" "$D/w/mobile/src-tauri/gen/android/app"

# gs_sub <body> — defines write_google_services (extracted BY NAME from
# build-android.sh), calls it with the fixture $secrets_dir/$root, then
# evaluates <body> in the SAME shell so an EXIT trap fires on the way out.
gs_sub() {
    sh -c '
        set -u
        secrets_dir=$1
        root=$2
        ba=$3
        body_script=$4
        body=$(sed -n "/^write_google_services()/,/^}/p" "$ba")
        [ -n "$body" ] || { echo "write_google_services() not found in $ba" >&2; exit 1; }
        eval "$body"
        write_google_services
        eval "$body_script"
    ' sh "$D/secrets" "$D/w" "$BA" "$1"
}

GS_TARGET="$D/w/mobile/src-tauri/gen/android/app/google-services.json"
GS_FIXTURE_B64=$(printf '%s' '{"project_info":{"project_id":"synthetic-push"}}' | base64 | tr -d '\n')

# 1. Decode: the synthetic secret becomes the target file, mode 600.
printf '%s\n' "$GS_FIXTURE_B64" > "$D/secrets/GOOGLE_SERVICES_JSON_B64"
rm -f "$GS_TARGET"
if gs_sub '
    [ -f "$root/mobile/src-tauri/gen/android/app/google-services.json" ] || exit 1
    grep -qF "synthetic-push" "$root/mobile/src-tauri/gen/android/app/google-services.json" || exit 1
    [ "$(stat -c "%a" "$root/mobile/src-tauri/gen/android/app/google-services.json")" = "600" ] || exit 1
'; then
    ok "gs: decode writes the synthetic google-services.json with mode 600"
else
    bad "gs: decode writes the synthetic google-services.json with mode 600 (write_google_services did not produce the file, its content, or mode 600)"
fi

# 2. Cleanup: the decoded file is removed on exit — including a failure.
#    Each body proves the decode ran INSIDE the subshell (file present /
#    controlled exit code), so a missing write_google_services cannot pass
#    these checks vacuously.
printf '%s\n' "$GS_FIXTURE_B64" > "$D/secrets/GOOGLE_SERVICES_JSON_B64"
rm -f "$GS_TARGET"
if gs_sub '[ -f "$root/mobile/src-tauri/gen/android/app/google-services.json" ] || exit 5' \
        >/dev/null 2>&1 \
   && [ ! -f "$GS_TARGET" ]; then
    ok "gs: decoded file removed on exit"
else
    bad "gs: decoded file removed on exit ($GS_TARGET survived the subshell's exit, or the decode never ran)"
fi
printf '%s\n' "$GS_FIXTURE_B64" > "$D/secrets/GOOGLE_SERVICES_JSON_B64"
rm -f "$GS_TARGET"
out=$(gs_sub 'exit 7' 2>&1) && rc=0 || rc=$?
if [ "$rc" = 7 ] && [ ! -f "$GS_TARGET" ]; then
    ok "gs: decoded file removed on a failing exit too"
else
    bad "gs: decoded file removed on a failing exit too (rc=$rc — expected the controlled-failure exit 7 with the decode removed on the way out; output: $out)"
fi

# 3. Missing config: no secret AND no manual file ⇒ fail loudly naming the
#    expected target path.
rm -f "$D/secrets/GOOGLE_SERVICES_JSON_B64" "$GS_TARGET"
out=$(gs_sub 'true' 2>&1) && rc=0 || rc=$?
if [ "$rc" != 0 ] && printf '%s' "$out" | grep -qF "google-services.json"; then
    ok "gs: missing config fails loudly naming the expected path"
else
    bad "gs: missing config fails loudly naming the expected path (rc=$rc, output: $out)"
fi

# 4. Manual placement: no secret but the file is already at the app path
#    (allowed by design for local builds) ⇒ the build proceeds and the
#    manual file is KEPT (the cleanup only removes what it decoded).
printf '%s' '{"project_info":{"project_id":"manual-placement"}}' > "$GS_TARGET"
out=$(gs_sub 'true' 2>&1) && rc=0 || rc=$?
if [ "$rc" = 0 ] && [ -f "$GS_TARGET" ] \
   && grep -qF 'manual-placement' "$GS_TARGET"; then
    ok "gs: manual placement is kept (no secret, file present ⇒ success, file survives)"
else
    bad "gs: manual placement is kept (rc=$rc, output: $out)"
fi

# ── Make + workflow secret wiring (Android mobile jobs only) ─────────────

grep_ok_live "make: mobile-android passes GOOGLE_SERVICES_JSON_B64 into /run/secrets" \
    'GOOGLE_SERVICES_JSON_B64' "$MK"
grep_ok "workflow: mobile.yml passes GOOGLE_SERVICES_JSON_B64" \
    'secrets.GOOGLE_SERVICES_JSON_B64' "$MOBILEWF"
grep_ok "workflow: release.yml passes GOOGLE_SERVICES_JSON_B64" \
    'secrets.GOOGLE_SERVICES_JSON_B64' "$RELEASEWF"
# Scoped to the Android mobile jobs — unrelated desktop/server/ios builds
# must not receive the secret.
grep_bad "workflow: ci.yml does NOT pass GOOGLE_SERVICES_JSON_B64" \
    'GOOGLE_SERVICES_JSON_B64' "$CI"
grep_bad "workflow: ios.yml does NOT pass GOOGLE_SERVICES_JSON_B64" \
    'GOOGLE_SERVICES_JSON_B64' "$IOSWF"

# ── smoke-android.sh — the built APK carries the push surface ────────────

grep_ok_live "smoke: asserts POST_NOTIFICATIONS in the built APK" \
    'POST_NOTIFICATIONS' "$SA"
grep_ok_live "smoke: asserts the peakbot_push channel in the built APK" \
    'peakbot_push' "$SA"

# ── YAGNI guards (GREEN from day one — a later slice adding one fails) ───

grep_bad "yagni: no APNs in the mobile Kotlin or plugin" 'apns' "$SVC_KT" "$MAIN_KT" "$PUSH_KT" "$PUSH_RS"
grep_bad "yagni: no WebPush in the mobile Rust glue" 'webpush' "$root"/mobile/src-tauri/src/*.rs

# ── PASS B — reconciliation triggers + serialized sync ───────────────────
# RED until the implementation lands: push.rs, LocalCore::push_sync and the
# trigger wiring do not exist yet. The behaviour lives in Rust
# (tests/cloud_push_sync_tests.rs), the mobile DTOs
# (mobile/src-tauri/tests/push_status.rs) and vitest
# (web/src/push.test.ts, web/src/cloud/PushToggle.test.tsx); these checks
# only lock the seam names and that every trigger path reaches them.

grep_ok "core: LocalCore owns the push_sync seam (src/embed.rs)" \
    'push_sync' "$root/src/embed.rs"
grep_ok "push.rs: the bridge triggers syncs through LocalCore::push_sync" \
    'push_sync' "$PUSH_RS"
# Launch + foreground/resume triggers: the shell lifecycle files own those
# signals (local.rs = core lifecycle, lib.rs = foreground wiring); at least
# one of them must reach the sync seam — triggers are never un-wired.
if grep -qF 'push_sync' \
        "$root/mobile/src-tauri/src/local.rs" "$root/mobile/src-tauri/src/lib.rs" 2>/dev/null; then
    ok "triggers: launch/foreground glue reaches push_sync (local.rs or lib.rs)"
else
    bad "triggers: launch/foreground glue must reach LocalCore::push_sync (no push_sync in local.rs or lib.rs)"
fi
# Cloud-becoming-Active trigger: a file on the sync path watches the state.
if grep -qF 'CloudState' \
        "$PUSH_RS" "$root/src/embed.rs" \
        "$root/mobile/src-tauri/src/local.rs" "$root/mobile/src-tauri/src/lib.rs" 2>/dev/null; then
    ok "triggers: cloud-becoming-Active watcher references CloudState (sync path)"
else
    bad "triggers: the cloud-becoming-Active trigger must watch CloudState on the sync path (push.rs / embed.rs / local.rs / lib.rs)"
fi
# Serialized syncs: overlapping triggers serialize on the sync path (a
# mutex/semaphore), never interleave, never grow a pending queue.
if grep -qE 'Mutex|Semaphore' "$PUSH_RS" "$root/src/embed.rs" 2>/dev/null; then
    ok "sync: overlapping syncs serialize (Mutex/Semaphore on the sync path)"
else
    bad "sync: overlapping syncs must serialize (no Mutex/Semaphore in push.rs or embed.rs — a pending queue is not the fix)"
fi

# ── verdict ──────────────────────────────────────────────────────────────

echo
echo "android-push-contracts: $PASS passed, $FAIL failed"
if [ "$FAIL" -ne 0 ]; then
    printf 'failing checks:\n%s\n' "$FAILED"
    exit 1
fi
exit 0