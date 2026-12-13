#!/bin/sh
#
# publish-sidestore.sh — publish one stable release to the PeakBot SideStore
# source (shifu bucket, peakbot/sidestore/ prefix). CI-only: the
# .gitea/workflows/ios.yml job invokes it after the unsigned build.
#
# Usage: publish-sidestore.sh --tag X.Y.Z --ipa <path> --date YYYY-MM-DD
#
# Invariants (the ones that bite):
#   * CI must be "true" — this never runs by laptop accident.
#   * The TAG is the version and the IPA is the truth: the artifact is fully
#     validated (zip, bundle id, version, genuinely unsigned) BEFORE the
#     first rclone call, so a bad artifact never leaves a partial publish.
#   * rclone copyto only — immutable under <v>/, mutable icon.png /
#     source.json. source.json uploads LAST and is derived from the REMOTE
#     entry set (never read-merge-write of a local source). No deletes, no
#     sync, no rollback: a failed run is re-run, never undone.
#   * Secrets ride in RCLONE_CONFIG_SHIFU_* env vars — never argv, never output.
set -eu

script_dir=$(cd "$(dirname "$0")" >/dev/null 2>&1 && pwd)
root=$(cd "$script_dir/../.." >/dev/null 2>&1 && pwd)

die() { echo "❌ $*" >&2; exit 1; }

# ── CLI ────────────────────────────────────────────────────────────────────
tag=''; ipa=''; date=''
while [ $# -gt 0 ]; do
  case "$1" in
    --tag)  [ $# -ge 2 ] || die "--tag needs a value";  tag=$2;  shift 2 ;;
    --ipa)  [ $# -ge 2 ] || die "--ipa needs a value";  ipa=$2;  shift 2 ;;
    --date) [ $# -ge 2 ] || die "--date needs a value"; date=$2; shift 2 ;;
    *) die "usage: $(basename "$0") --tag X.Y.Z --ipa <path> --date YYYY-MM-DD" ;;
  esac
done
[ -n "$tag" ]  || die "--tag is required"
[ -n "$ipa" ]  || die "--ipa is required"
[ -n "$date" ] || die "--date is required"

# ── gates (all before any rclone call) ─────────────────────────────────────
[ "${CI:-}" = "true" ] || die "CI must be 'true' — the publisher only runs in CI"
# Stable X.Y.Z only: the workflow triggers on '[0-9]*', rc tags never publish.
printf '%s' "$tag" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' \
    || die "tag '$tag' is not a stable X.Y.Z"
printf '%s' "$date" | grep -Eq '^[0-9]{4}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])$' \
    || die "date '$date' is not YYYY-MM-DD"
[ -f "$ipa" ] || die "IPA not found: $ipa"
[ -s "$ipa" ] || die "IPA is empty: $ipa"

# ── validate the actual artifact ────────────────────────────────────────────
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
unzip -q "$ipa" -d "$tmp/x" || die "the IPA is not a valid zip: $ipa"
app="$tmp/x/Payload/PeakBot.app"
[ -f "$app/Info.plist" ] || die "no Payload/PeakBot.app/Info.plist in the IPA"
[ ! -e "$app/_CodeSignature" ] \
    || die "the artifact is signed (_CodeSignature present) — publish the UNSIGNED .ipa"
[ ! -e "$app/embedded.mobileprovision" ] \
    || die "the artifact carries embedded.mobileprovision — publish the UNSIGNED .ipa"
bundle=$(plutil -extract CFBundleIdentifier raw "$app/Info.plist") || bundle=
[ "$bundle" = "sh.shifu.mobile" ] || die "bundle id '$bundle' ≠ sh.shifu.mobile"
ver=$(plutil -extract CFBundleShortVersionString raw "$app/Info.plist") || ver=
[ "$ver" = "$tag" ] || die "CFBundleShortVersionString '$ver' ≠ tag '$tag'"

# ── credentials (env-only; never in argv or output) ─────────────────────────
[ -n "${SHIFU_S3_ENDPOINT:-}" ]   || die "SHIFU_S3_ENDPOINT is empty"
[ -n "${SHIFU_S3_ACCESS_KEY:-}" ] || die "SHIFU_S3_ACCESS_KEY is empty"
[ -n "${SHIFU_S3_SECRET_KEY:-}" ] || die "SHIFU_S3_SECRET_KEY is empty"
command -v rclone >/dev/null 2>&1 || die "rclone is required"
command -v curl >/dev/null 2>&1   || die "curl is required"
export RCLONE_CONFIG_SHIFU_TYPE=s3 RCLONE_CONFIG_SHIFU_PROVIDER=Minio \
  RCLONE_CONFIG_SHIFU_ENDPOINT="$SHIFU_S3_ENDPOINT" \
  RCLONE_CONFIG_SHIFU_ACCESS_KEY_ID="$SHIFU_S3_ACCESS_KEY" \
  RCLONE_CONFIG_SHIFU_SECRET_ACCESS_KEY="$SHIFU_S3_SECRET_KEY" \
  RCLONE_CONFIG_SHIFU_REGION=us-east-1 RCLONE_CONFIG_SHIFU_FORCE_PATH_STYLE=true \
  RCLONE_S3_NO_CHECK_BUCKET=true

base="${SIDESTORE_BASE_URL:-}"
[ -n "$base" ] || base="https://shifu.patchnotes.com/peakbot/sidestore"
base=${base%/}
dest="shifu:shifu/peakbot/sidestore"
ipa_name="PeakBot-Mobile-$tag-ios-unsigned.ipa"
size=$(wc -c < "$ipa" | tr -d ' ')

if command -v sha256sum >/dev/null 2>&1; then
  sha=$(sha256sum "$ipa" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
  sha=$(shasum -a 256 "$ipa" | awk '{print $1}')
else
  die "sha256sum or shasum is required"
fi

# ── upload: immutable version dir first, mutable pointer last ───────────────
echo "🚀 Publishing $tag to $base ..."
rclone copyto --immutable --checksum \
  --header-upload "Cache-Control: public, max-age=31536000, immutable" \
  "$ipa" "$dest/$tag/$ipa_name"
printf '%s  %s\n' "$sha" "$ipa_name" > "$tmp/SHA256SUMS"
rclone copyto --immutable --checksum \
  --header-upload "Cache-Control: public, max-age=31536000, immutable" \
  "$tmp/SHA256SUMS" "$dest/$tag/SHA256SUMS"
printf '{"version":"%s","date":"%s","size":%s}\n' "$tag" "$date" "$size" > "$tmp/entry.json"
rclone copyto --immutable --checksum \
  --header-upload "Cache-Control: public, max-age=31536000, immutable" \
  "$tmp/entry.json" "$dest/$tag/entry.json"
icon="$root/mobile/src-tauri/icons/icon.png"
[ -f "$icon" ] || die "icon not found: $icon"
rclone copyto "$icon" "$dest/icon.png"

# source.json is DERIVED FROM THE REMOTE ENTRY SET: materialise every remote
# <v>/entry.json, then let the generator produce the source. Never a local
# read-merge-write — the bucket is the only truth.
entries="$tmp/entries"; mkdir -p "$entries"
rclone lsf "$dest/" > "$tmp/lsf.txt" || die "rclone lsf failed"
while IFS= read -r name; do
  case "$name" in */) v=${name%/} ;; *) continue ;; esac
  [ -n "$v" ] || continue
  mkdir -p "$entries/$v"
  rclone cat "$dest/$v/entry.json" > "$entries/$v/entry.json" 2>/dev/null \
      || rm -rf "$entries/$v"
done < "$tmp/lsf.txt"
sh "$script_dir/sidestore-source.sh" "$entries" "$base" > "$tmp/source.json"
rclone copyto --header-upload "Content-Type: application/json; charset=utf-8" \
  "$tmp/source.json" "$dest/source.json"

# ── public verification (bounded retries; fatal after 5 attempts) ───────────
fetch_public() { # <url> <local-out>
  i=1
  while :; do
    if curl -fsSL -o "$2" "$1"; then return 0; fi
    [ "$i" -lt 5 ] || { echo "❌ public fetch failed after $i attempts: $1" >&2; return 1; }
    i=$((i + 1)); sleep 1
  done
}
fetch_public "$base/$tag/$ipa_name" "$tmp/pub.ipa" \
  || die "the public IPA does not match what was uploaded"
cmp -s "$ipa" "$tmp/pub.ipa" || die "public IPA bytes ≠ uploaded bytes"
fetch_public "$base/source.json" "$tmp/pub.source.json" || die "public source.json fetch failed"
cmp -s "$tmp/source.json" "$tmp/pub.source.json" \
  || die "public source.json ≠ uploaded source.json"

echo "✅ $tag published — $base/source.json now lists it"