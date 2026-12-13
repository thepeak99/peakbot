#!/bin/sh
#
# build-ios.sh — PeakBot Mobile iOS .ipa build.
#
# Host script on the Mac (Xcode can't run in a container). The single
# entry point for `make mobile-ios` and `make mobile-ios-unsigned`.
#
# Steps:
#   1. assert the pinned Xcode (axlotl floor: 26.3)
#   2. APPLE_DEVELOPMENT_TEAM from the human's environment (never the repo)
#      — signed mode only; --unsigned needs no team
#   3. web/dist (always rebuilt — the Local core embeds the SPA)
#   4. cd mobile && npm ci (@tauri-apps/cli 2.12.4 devDependency)
#   5. signed:   npm run tauri -- ios build --target aarch64
#                --export-method app-store-connect
#      unsigned: npm run tauri -- ios build --target aarch64 --no-sign
#   6. output/mobile/PeakBot-Mobile-<v>-ios[-unsigned].ipa (<v> from
#      tauri.conf.json). Unsigned mode validates the produced IPA first
#      (bundle id, short version, no _CodeSignature / embedded.mobileprovision).
#
# Signing identities never go to the agent: no xtrace, and the team
# arrives as the human's env var, never on argv.

set -eu

UNSIGNED=0
case "${1:-}" in
  --unsigned) UNSIGNED=1 ;;
  "") ;;
  *) echo "usage: $(basename "$0") [--unsigned]" >&2; exit 1 ;;
esac

# The worktree root (this script lives at mobile/scripts/).
root=$(cd "$(dirname "$0")/../.." && pwd)
mobile="$root/mobile"

# brew is not on a non-login ssh PATH: extend for BOTH prefixes
# (Intel /usr/local, Apple silicon /opt/homebrew) + the pinned node/cargo.
# ~/.cargo/bin goes FIRST: brew may carry its own `rust` formula (axlotl:
# 1.100.0) whose cargo ignores rust-toolchain.toml and has no iOS std.
export PATH="$HOME/.cargo/bin:/usr/local/bin:/opt/homebrew/bin:$HOME/.local/opt/node-v22.23.4-darwin-x64/bin:$PATH"
# The pinned Xcode (axlotl: 26.3) — xcode-select may point elsewhere.
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode-26.3.0.app/Contents/Developer}"

# 1. Pinned Xcode: the current upload floor (Xcode 27 needs Tahoe
#    26.6, which axlotl can't run).
xcode_line=$(xcodebuild -version | head -n 1)
case "$xcode_line" in
  "Xcode 26.3") ;;
  *) echo "❌ expected the pinned Xcode 26.3, found: $xcode_line" >&2; exit 1 ;;
esac
echo "🛠️  $xcode_line"

# 2. The team comes from the human's environment — never from the repo.
#    Unsigned mode (SideStore) is built without a signing identity, so the
#    team gate applies to the signed mode only.
if [ "$UNSIGNED" -eq 0 ]; then
  [ -n "${APPLE_DEVELOPMENT_TEAM:-}" ] \
      || { echo "❌ APPLE_DEVELOPMENT_TEAM is not set (the human's team)" >&2; exit 1; }
  export APPLE_DEVELOPMENT_TEAM
fi

# Version: mobile/src-tauri/tauri.conf.json (the single source of truth;
# the Makefile's release-bump keeps it in sync with the root Cargo.toml).
VERSION=$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
    "$mobile/src-tauri/tauri.conf.json" | head -n 1)
[ -n "$VERSION" ] \
    || { echo "❌ could not read version from mobile/src-tauri/tauri.conf.json" >&2; exit 1; }
echo "📱 PeakBot Mobile $VERSION (iOS)"

# 3. The Local core embeds the SPA from web/dist (like build-android).
echo "🕸️  building the SPA (make web equivalent)..."
(cd "$root/web" && npm ci --no-audit --no-fund && npm run build)
touch "$root/web/dist/.gitkeep"

# 4. The CLI is a devDependency in mobile/package.json — always go
#    through `npm run tauri --`, never a global tauri.
(cd "$mobile" && npm ci --no-audit --no-fund)

# 5. The app archive (+ export in signed mode). Tauri 2.12's `ios build`
#    archives the app; the team + export method produce the store .ipa,
#    --no-sign produces the unsigned .ipa SideStore installs.
find "$mobile/src-tauri/gen/apple/build" -name '*.ipa' -exec rm -f {} + 2>/dev/null || true
if [ "$UNSIGNED" -eq 1 ]; then
  echo "🔨 npm run tauri -- ios build --target aarch64 --no-sign --ci"
  (cd "$mobile" && npm run tauri -- ios build --target aarch64 --no-sign --ci)
else
  echo "🔨 npm run tauri -- ios build --target aarch64 --export-method app-store-connect"
  (cd "$mobile" && npm run tauri -- ios build --target aarch64 \
      --export-method app-store-connect --ci)
fi

# 6. Deliverable: output/mobile/PeakBot-Mobile-<v>-ios[-unsigned].ipa.
# Tauri exports it under gen/apple/build/<arch>/ (cargo-mobile2 export_dir).
ipa_src=$(find "$mobile/src-tauri/gen/apple/build" -name '*.ipa' 2>/dev/null | head -n 1)
[ -n "$ipa_src" ] && [ -f "$ipa_src" ] \
    || { echo "❌ no .ipa found under $mobile/src-tauri/gen/apple/build" >&2; exit 1; }
mkdir -p "$root/output/mobile"

if [ "$UNSIGNED" -eq 1 ]; then
  # The unsigned artifact is the SideStore truth — validate it before
  # delivering: right bundle, right version, genuinely unsigned.
  vtmp=$(mktemp -d)
  trap 'rm -rf "$vtmp"' EXIT
  unzip -q "$ipa_src" -d "$vtmp/x" \
      || { echo "❌ the .ipa is not a valid zip: $ipa_src" >&2; exit 1; }
  app="$vtmp/x/Payload/PeakBot.app"
  [ -f "$app/Info.plist" ] \
      || { echo "❌ no Payload/PeakBot.app/Info.plist in the IPA" >&2; exit 1; }
  [ ! -e "$app/_CodeSignature" ] \
      || { echo "❌ the IPA is signed (_CodeSignature present) — --unsigned expects unsigned" >&2; exit 1; }
  [ ! -e "$app/embedded.mobileprovision" ] \
      || { echo "❌ the IPA carries embedded.mobileprovision — --unsigned expects unsigned" >&2; exit 1; }
  bundle=$(plutil -extract CFBundleIdentifier raw "$app/Info.plist") || bundle=
  [ "$bundle" = "sh.shifu.mobile" ] \
      || { echo "❌ bundle id '$bundle' ≠ sh.shifu.mobile" >&2; exit 1; }
  ver=$(plutil -extract CFBundleShortVersionString raw "$app/Info.plist") || ver=
  [ "$ver" = "$VERSION" ] \
      || { echo "❌ CFBundleShortVersionString '$ver' ≠ tauri.conf.json version '$VERSION'" >&2; exit 1; }
  out="$root/output/mobile/PeakBot-Mobile-$VERSION-ios-unsigned.ipa"
else
  out="$root/output/mobile/PeakBot-Mobile-$VERSION-ios.ipa"
fi
cp "$ipa_src" "$out"
ls -lh "$out"
echo "✅ $out"
[ "$UNSIGNED" -eq 1 ] || echo "   (the human uploads it: Transporter / xcrun altool)"
