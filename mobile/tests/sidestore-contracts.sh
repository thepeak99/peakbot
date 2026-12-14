#!/bin/sh
#
# sidestore-contracts.sh — contract tests for the PeakBot SideStore
# distribution (in the style of tests/release.sh + mobile/tests/ios-contracts.sh).
#
# Locks the SideStore distribution implementation:
#   - mobile/scripts/build-ios.sh: the `--unsigned` mode (pinned Tauri CLI
#     `ios build --target aarch64 --no-sign --ci`, no APPLE_DEVELOPMENT_TEAM
#     required, no --export-method, output
#     output/mobile/PeakBot-Mobile-<v>-ios-unsigned.ipa, and the produced
#     IPA checked for bundle id / short version / no _CodeSignature / no
#     embedded.mobileprovision)
#   - mobile/scripts/sidestore-source.sh: the pure source.json generator
#   - mobile/scripts/publish-sidestore.sh: the CI-only publisher
#   - .gitea/workflows/ios.yml: the tag-push (+ input-less dispatch) macOS
#     workflow with the sidestore-publish concurrency group and the
#     canonical-IPA retry/reuse check. The dispatch-vs-push branch keys on
#     GITHUB_EVENT_NAME (never GITHUB_REF_TYPE), the build consumes the
#     TRIGGERING/WORKSPACE ref (Resolve never detaches onto $TAG's tree —
#     TAG is publication identity/date only), and the named tool
#     preflight covers the lane's WHOLE toolset — incl. cargo, xcodebuild,
#     unzip, plutil, cmp and sha256sum|shasum.
#   - Makefile: the mobile-ios-unsigned target (PHONY + help)
# The signed-mode and RELEASE_ASSETS checks are GREEN guards — they must
# stay green.
#
# BEHAVIOURAL FAKES (all on PATH under $D/bin, Linux-hermetic — no network,
# no macOS, no production credentials):
#   npm        — logs argv; on `ios build` produces the fixture IPA at
#                $PWD/src-tauri/gen/apple/build/aarch64/peakbot.ipa (content
#                = $FAKE_IPA_CONTENT); on `run build` creates ./dist (the
#                script's web/dist touch step).
#   xcodebuild — prints "Xcode 26.3" (the pinned version build-ios asserts).
#   unzip      — a fixture "IPA" is a kv text file
#                ($UNZIP_FIXTURES/<base>.kv: bundle=…, version=…, signed=…,
#                provision=…); the fake "extracts" Payload/PeakBot.app with
#                Info.plist (the kv file itself) plus _CodeSignature /
#                embedded.mobileprovision per the flags. UNZIP_FAIL=<base>
#                exits 1 (invalid zip).
#   plutil     — reads the kv file: `-extract KEY raw [-o OUT] FILE`,
#                `-p FILE`, `-lint FILE`; missing key/file → exit 1.
#   rclone     — copyto (src/dst, --immutable, --header-upload, writes into
#                $SHIFU_FAKE_ROOT, `immutable file modified` on a changed
#                bytes conflict), lsf + cat over $SHIFU_FAKE_ROOT; anything
#                else exits 1 (a stray `sync`/`delete` fails the run).
#   curl       — logs argv; serves shifu.patchnotes.com URLs from
#                $SHIFU_FAKE_ROOT (missing key → exit 22). CURL_FAIL_ALL=1
#                fails every request (verification-retry test).
#
# CONTRACT CHOICES DOCUMENTED IN TEST NAMES:
#   * the generator EXCLUDES prerelease entries (0.31.0-rc.1 never appears
#     in source.json) but REJECTS malformed versions/dates/sizes;
#   * the publisher rejects prerelease TAGS (stable X.Y.Z only, like the
#     generator and the workflow's '[0-9]*' trigger);
#   * entries-dir layout: any <entries>/<dir>/entry.json (the generator
#     discovers them with `find <entries-dir> -name entry.json`);
#   * "bounded retries" = at least 2 attempts, at most 6 (C20).
#
# Requires: sh, jq, make, git, standard coreutils (same floor as
# tests/release.sh). The `Mobile clippy + test` step of the desktop job
# (ci.yml) installs jq before invoking contracts.sh → this suite — that
# live line is guarded in contracts.sh. Runs NO docker, NO cargo, NO
# network.
#
# Run:  sh mobile/tests/sidestore-contracts.sh   (standalone, from anywhere)
#       sh mobile/tests/contracts.sh             (CI entry point — calls this)
# Exit: 0 when every check passes (GREEN); 1 with a failing-check list
#       otherwise (each failure names the broken implementation piece).

set -u

# Clear preflight: without jq every check would fail misleadingly.
command -v jq >/dev/null 2>&1 || { echo "❌ sidestore-contracts.sh requires jq" >&2; exit 1; }

script_dir=$(cd "$(dirname "$0")" >/dev/null 2>&1 && pwd)
root=$(cd "$script_dir/../.." >/dev/null 2>&1 && pwd)

BI="$root/mobile/scripts/build-ios.sh"
GS="$root/mobile/scripts/sidestore-source.sh"
PS="$root/mobile/scripts/publish-sidestore.sh"
IW="$root/.gitea/workflows/ios.yml"
MK="$root/Makefile"
TCJ="$root/mobile/src-tauri/tauri.conf.json"

# The mobile version under test (build-ios.sh reads it from tauri.conf.json).
MV=$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$TCJ" | head -n 1)
[ -n "$MV" ] || { echo "❌ could not read version from mobile/src-tauri/tauri.conf.json" >&2; exit 1; }

PASS=0
FAIL=0
FAILED=""

ok()  { PASS=$((PASS+1)); echo "✅ $1"; }
bad() { FAIL=$((FAIL+1)); FAILED="${FAILED}  - $1\n"; echo "❌ $1"; }

# grep_ok <name> <fixed-string> <file>
grep_ok() {
    if grep -qF -- "$2" "$3" 2>/dev/null; then ok "$1"; else bad "$1 (missing: $2 in $3)"; fi
}

# grep_bad <name> <fixed-string> <file> — passes when the string is ABSENT.
# A MISSING file also passes (nothing forbidden can live in it).
grep_bad() {
    if grep -qF -- "$2" "$3" 2>/dev/null; then bad "$1 (forbidden: $2 in $3)"; else ok "$1"; fi
}

# grep_ok_live <name> <fixed-string> <file> — non-comment line only.
grep_ok_live() {
    if grep -v '^[[:space:]]*#' "$3" 2>/dev/null | grep -qF -- "$2"; then ok "$1"; else bad "$1 (missing live: $2 in $3)"; fi
}

# grep_ok_re <name> <extended-regex> <file>
grep_ok_re() {
    if grep -qE -- "$2" "$3" 2>/dev/null; then ok "$1"; else bad "$1 (missing pattern: $2 in $3)"; fi
}

# grep_bad_re <name> <extended-regex> <file> — passes when NO line matches.
grep_bad_re() {
    if grep -qE -- "$2" "$3" 2>/dev/null; then bad "$1 (forbidden pattern: $2 in $3)"; else ok "$1"; fi
}

# ── fake infrastructure ────────────────────────────────────────────────────

D=$(mktemp -d)
workdirs="$D"
cleanup() { [ -n "$workdirs" ] && rm -rf $workdirs; }
trap cleanup EXIT

mkdir -p "$D/bin" "$D/home" "$D/fixtures" "$D/shifu" "$D/ipas"

# The fixture IPAs are kv text files. Each test points FAKE_IPA_CONTENT /
# the publisher's --ipa at one of them.
mkfixture() { # $1 = name, $2 = bundle, $3 = version, $4 = signed(0|1), $5 = provision(0|1)
    printf 'CFBundleIdentifier=%s\nCFBundleShortVersionString=%s\nsigned=%s\nprovision=%s\n' \
        "$2" "$3" "$4" "$5" > "$D/fixtures/$1.kv"
    cp "$D/fixtures/$1.kv" "$D/ipas/$1.ipa"
}
mkfixture unsigned-ok sh.shifu.mobile "$MV" 0 0
mkfixture signed      sh.shifu.mobile "$MV" 1 1
mkfixture wrong-bundle com.other.app  "$MV" 0 0
mkfixture wrong-version sh.shifu.mobile 0.0.1 0 0
# zero.ipa is deliberately 0 bytes (the publisher's nonzero-size check).
: > "$D/ipas/zero.ipa"
printf 'CFBundleIdentifier=sh.shifu.mobile\nCFBundleShortVersionString=%s\nsigned=0\nprovision=0\n' "$MV" > "$D/fixtures/zero.kv"
mkfixture badzip sh.shifu.mobile "$MV" 0 0   # UNZIP_FAIL=badzip → invalid zip

cat > "$D/bin/npm" <<'FAKENPM'
#!/bin/sh
printf '%s\n' "$*" >> "$NPM_LOG"
case "$*" in
  *"ios build"*)
    d="$PWD/src-tauri/gen/apple/build/aarch64"
    mkdir -p "$d"
    # Name the produced IPA after its fixture (basename .kv → .ipa) so the
    # fake unzip finds $UNZIP_FIXTURES/<base>.kv.
    src="${FAKE_IPA_CONTENT:-/dev/null}"
    base=$(basename "$src" .kv)
    cat "$src" > "$d/$base.ipa"
    ;;
  *"run build"*)
    mkdir -p "$PWD/dist"
    ;;
esac
exit 0
FAKENPM

cat > "$D/bin/xcodebuild" <<'FAKEXCB'
#!/bin/sh
echo "Xcode 26.3"
echo "Build version 17E Simplified"
exit 0
FAKEXCB

cat > "$D/bin/unzip" <<'FAKEUNZIP'
#!/bin/sh
printf '%s\n' "$*" >> "$UNZIP_LOG"
ipa=''; dest=''; prev=''
for a in "$@"; do
  case "$prev" in -d) dest=$a ;; esac
  case "$a" in
    -d) prev='-d'; continue ;;
    -*) prev=''; continue ;;
  esac
  prev=''
  case "$a" in *.ipa) ipa=$a ;; esac
done
[ -n "$ipa" ] || { echo "fake unzip: no .ipa argument in: $*" >&2; exit 2; }
base=$(basename "$ipa"); base=${base%.ipa}
if [ "${UNZIP_FAIL:-}" = "$base" ]; then echo "fake unzip: forced failure $base" >&2; exit 1; fi
fx="$UNZIP_FIXTURES/$base.kv"
[ -f "$fx" ] || { echo "fake unzip: no fixture for $base" >&2; exit 3; }
out=${dest:-.}
app="$out/Payload/PeakBot.app"
mkdir -p "$app"
cp "$fx" "$app/Info.plist"
if grep -q '^signed=1' "$fx"; then
  mkdir -p "$app/_CodeSignature"
  : > "$app/_CodeSignature/CodeResources"
fi
grep -q '^provision=1' "$fx" && : > "$app/embedded.mobileprovision"
exit 0
FAKEUNZIP

cat > "$D/bin/plutil" <<'FAKEPLUTIL'
#!/bin/sh
printf '%s\n' "$*" >> "$PLUTIL_LOG"
mode=''; key=''; out=''; file=''
while [ $# -gt 0 ]; do
  case "$1" in
    -extract) mode=extract; key=${2:-}; shift 2; continue ;;
    -p)       mode=p; shift; continue ;;
    -lint)    mode=lint; shift; continue ;;
    -o)       out=${2:-}; shift 2; continue ;;
    raw|json|xml|binary1|dict|order) shift; continue ;;
    -*) shift; continue ;;
    *) [ -z "$file" ] && file=$1; shift ;;
  esac
done
{ [ -n "$file" ] && [ -f "$file" ]; } || exit 1
case "$mode" in
  extract)
    grep -qm1 "^$key=" "$file" || exit 1
    v=$(grep -m1 "^$key=" "$file" | cut -d= -f2-)
    if [ -n "$out" ] && [ "$out" != "-" ]; then printf '%s\n' "$v" > "$out"; else printf '%s\n' "$v"; fi
    ;;
  p)
    while IFS='=' read -r k v; do
      [ -n "$k" ] && printf '    "%s" => "%s";\n' "$k" "$v"
    done < "$file"
    ;;
  lint) exit 0 ;;
  *) exit 1 ;;
esac
exit 0
FAKEPLUTIL

cat > "$D/bin/rclone" <<'FAKERCLONE'
#!/bin/sh
: "${RCLONE_LOG:?fake rclone needs RCLONE_LOG}"
printf '%s\n' "$*" >> "$RCLONE_LOG"
sub=${1:-}
case "$sub" in
  copyto)
    shift
    immutable=0; src=''; dst=''; hdrs=''
    prev=''
    for a in "$@"; do
      case "$prev" in
        --header-upload) hdrs="${hdrs}${a}
"; prev=''; continue ;;
      esac
      case "$a" in
        --immutable)     immutable=1; prev=''; continue ;;
        --header-upload) prev=$a; continue ;;
        -*)              prev=''; continue ;;
        *) if [ -z "$src" ]; then src=$a; else dst=$a; fi; prev='' ;;
      esac
    done
    case "$dst" in
      shifu:shifu/*) key=${dst#shifu:shifu/} ;;
      *) echo "fake rclone: destination must be shifu:shifu/<key>, got: $dst" >&2; exit 1 ;;
    esac
    { [ -n "$src" ] && [ -f "$src" ]; } || { echo "fake rclone: source missing: $src" >&2; exit 1; }
    dest="$SHIFU_FAKE_ROOT/$key"
    if [ "$immutable" = "1" ] && [ -f "$dest" ] && ! cmp -s "$src" "$dest"; then
      echo "immutable file modified" >&2
      exit 1
    fi
    if [ "${RCLONE_FAIL_KEY:-}" = "$key" ]; then
      echo "fake rclone: forced failure for $key" >&2
      exit 1
    fi
    mkdir -p "$(dirname "$dest")"
    cp "$src" "$dest"
    printf '%s' "$hdrs" > "$SHIFU_FAKE_ROOT/$key.headers"
    exit 0 ;;
  lsf)
    shift
    for a in "$@"; do
      case "$a" in shifu:shifu/*) p=${a#shifu:shifu/} ;; *) continue ;; esac
      d="$SHIFU_FAKE_ROOT/$p"
      [ -d "$d" ] || continue
      for c in "$d"/*; do
        [ -e "$c" ] || continue
        n=$(basename "$c")
        if [ -d "$c" ]; then printf '%s/\n' "$n"; else printf '%s\n' "$n"; fi
      done
    done
    exit 0 ;;
  cat)
    shift
    for a in "$@"; do
      case "$a" in shifu:shifu/*) f="$SHIFU_FAKE_ROOT/${a#shifu:shifu/}" ;; *) continue ;; esac
      [ -f "$f" ] || exit 1
      cat "$f"
    done
    exit 0 ;;
  *)
    echo "fake rclone: unsupported subcommand: $*" >&2
    exit 1 ;;
esac
FAKERCLONE

cat > "$D/bin/curl" <<'FAKECURL'
#!/bin/sh
printf '%s\n' "$*" >> "$CURL_LOG"
url=''; ofile=''; wfmt=''; method=GET; prev=''
for a in "$@"; do
  case "$prev" in
    -o) ofile=$a; prev=''; continue ;;
    -w) wfmt=$a; prev=''; continue ;;
  esac
  case "$a" in
    -I|--head) method=HEAD; prev='' ;;
    -*) prev=$a ;;
    *) prev=''; [ -z "$url" ] && url=$a ;;
  esac
done
case "$url" in
  *shifu.patchnotes.com*)
    key=${url#*shifu.patchnotes.com/}
    f="$SHIFU_FAKE_ROOT/$key"
    { [ -f "$f" ] && [ "${CURL_FAIL_ALL:-}" != "1" ]; } || { echo "fake curl: no/failing object: $key" >&2; exit 22; }
    if [ "$method" = "HEAD" ]; then
      sz=$(wc -c < "$f" | tr -d ' ')
      [ -n "$wfmt" ] && printf '%s\n' "$wfmt" | sed "s/%header{content-length}/$sz/"
      exit 0
    fi
    if [ -n "$ofile" ]; then cp "$f" "$ofile"; else cat "$f"; fi
    exit 0 ;;
  *)
    exit 0 ;;
esac
FAKECURL

for f in npm xcodebuild unzip plutil rclone curl; do chmod +x "$D/bin/$f"; done

BASE="https://shifu.patchnotes.com/peakbot/sidestore"
IPA_NAME="PeakBot-Mobile-$MV-ios-unsigned.ipa"

# npm log line for the `ios build` invocation (empty when never run).
npm_ios_line() { grep -F 'ios build' "$D/npm.log" 2>/dev/null | head -n 1; }

# run_bios — runs build-ios.sh with the fakes on PATH. Globals:
#   FX   — fixture kv file for the produced IPA (default: unsigned-ok)
#   ARGS — extra argv for build-ios.sh (e.g. --unsigned)
#   TEAM — APPLE_DEVELOPMENT_TEAM value (default: empty = unset-for-the-script)
# Sets BIOS_RC / BIOS_OUT.
run_bios() {
    rm -f "$D/npm.log" "$D/unzip.log" "$D/plutil.log" \
          "$root/output/mobile/$IPA_NAME" "$root/output/mobile/PeakBot-Mobile-$MV-ios.ipa"
    BIOS_OUT=$( cd "$root" && \
      HOME="$D/home" \
      NPM_LOG="$D/npm.log" UNZIP_LOG="$D/unzip.log" PLUTIL_LOG="$D/plutil.log" \
      UNZIP_FIXTURES="$D/fixtures" \
      FAKE_IPA_CONTENT="${FX:-$D/fixtures/unsigned-ok.kv}" \
      APPLE_DEVELOPMENT_TEAM="${TEAM:-}" \
      PATH="$D/bin:$PATH" \
      sh "$BI" $ARGS 2>&1 )
    BIOS_RC=$?
}

# run_pub — runs publish-sidestore.sh with the fakes on PATH. Globals:
#   PUB_CI        — CI value (default true; PUB_CI_UNSET=1 drops CI)
#   PUB_BASE      — SIDESTORE_BASE_URL (default $BASE; PUB_BASE_UNSET=1 drops it)
# plus the fake knobs (CURL_FAIL_ALL, UNZIP_FAIL, RCLONE_FAIL_KEY, …).
# Sets PUB_RC / PUB_OUT.
run_pub() {
    rm -f "$D/rclone.log" "$D/curl.log" "$D/unzip.log" "$D/plutil.log"
    # An unset CI/BASE is delivered as an EMPTY assignment — every sane
    # check ([ "$CI" = true ], [ -n "${CI:-}" ]) treats it like unset.
    pub_ci="CI=${PUB_CI:-true}"
    pub_base="SIDESTORE_BASE_URL=${PUB_BASE-$BASE}"
    [ "${PUB_CI_UNSET:-0}" = 1 ] && pub_ci="CI="
    [ "${PUB_BASE_UNSET:-0}" = 1 ] && pub_base="SIDESTORE_BASE_URL="
    PUB_OUT=$( cd "$root" && \
      env "$pub_ci" "$pub_base" \
        SHIFU_S3_ENDPOINT="https://minio.fake:9000" \
        SHIFU_S3_ACCESS_KEY="AKfake" \
        SHIFU_S3_SECRET_KEY="shu-secret-xyz" \
        RCLONE_LOG="$D/rclone.log" CURL_LOG="$D/curl.log" \
        UNZIP_LOG="$D/unzip.log" PLUTIL_LOG="$D/plutil.log" \
        UNZIP_FIXTURES="$D/fixtures" SHIFU_FAKE_ROOT="$D/shifu" \
        PATH="$D/bin:$PATH" \
        sh "$PS" "$@" 2>&1 )
    PUB_RC=$?
}

# run_gen <entries-dir> <base-url> — sets GEN_RC / GEN_OUT (stdout only).
run_gen() {
    GEN_OUT=$( sh "$GS" "$1" "$2" 2>"$D/gen.err" )
    GEN_RC=$?
}

# mkent <name> <entries-root> — fresh entries root for one test.
mkent() {
    E="$D/ent-$1"
    rm -rf "$E"; mkdir -p "$E"
}

# rclone copyto destinations, in invocation order.
rc_dsts() { grep -E '^copyto ' "$D/rclone.log" 2>/dev/null | sed 's/^copyto //' | awk '{print $NF}'; }

# ══ A: build-ios.sh --unsigned ═════════════════════════════════════════════

if [ ! -f "$BI" ]; then
    bad "A00 mobile/scripts/build-ios.sh exists"
else
    # Static locks (live lines — header comments naming the flag cannot
    # satisfy them).
    grep_ok_live "A01 build-ios.sh parses --unsigned" "--unsigned" "$BI"
    grep_ok_live "A02 unsigned build passes --no-sign to the pinned Tauri CLI" "--no-sign" "$BI"
    grep_ok_live "A03 unsigned deliverable is named -ios-unsigned.ipa" "ios-unsigned.ipa" "$BI"
fi

# A04/A05: behavioural — the unsigned build needs NO team and produces
# output/mobile/PeakBot-Mobile-<v>-ios-unsigned.ipa via
# `npm run tauri -- ios build --target aarch64 --no-sign --ci` (no
# --export-method).
ARGS="--unsigned"
run_bios
if [ "$BIOS_RC" -eq 0 ] && [ -f "$root/output/mobile/$IPA_NAME" ] \
    && cmp -s "$root/output/mobile/$IPA_NAME" "$D/fixtures/unsigned-ok.kv"; then
    ok "A04 build-ios --unsigned: no team required, produces PeakBot-Mobile-$MV-ios-unsigned.ipa"
else
    bad "A04 build-ios --unsigned: no team required, produces PeakBot-Mobile-$MV-ios-unsigned.ipa (rc=$BIOS_RC: $(printf '%s' "$BIOS_OUT" | head -1))"
fi
# A05: the ios-build invocation itself. TEAM is set so the run gets past
# the team gate either way — the assertion stays valid in both modes
# (in unsigned mode the team is simply not required).
ARGS="--unsigned"; TEAM="T1234567890"
run_bios
unset TEAM
il=$(npm_ios_line)
if [ -n "$il" ] && printf '%s' "$il" | grep -qF -- '--no-sign' \
    && printf '%s' "$il" | grep -qF -- '--target aarch64' \
    && printf '%s' "$il" | grep -qF -- '--ci' \
    && ! printf '%s' "$il" | grep -qF -- '--export-method'; then
    ok "A05 build-ios --unsigned: ios build --target aarch64 --no-sign --ci, no --export-method"
else
    bad "A05 build-ios --unsigned: ios build --target aarch64 --no-sign --ci, no --export-method (ios-build line: ${il:-<none>})"
fi

# A06/A07: GREEN guards — the signed mode keeps its contract.
ARGS=""
run_bios
if [ "$BIOS_RC" -ne 0 ] && printf '%s' "$BIOS_OUT" | grep -qF 'APPLE_DEVELOPMENT_TEAM'; then
    ok "A06 build-ios signed mode still requires APPLE_DEVELOPMENT_TEAM"
else
    bad "A06 build-ios signed mode still requires APPLE_DEVELOPMENT_TEAM (rc=$BIOS_RC)"
fi
TEAM="T1234567890"
run_bios
il=$(npm_ios_line)
if [ "$BIOS_RC" -eq 0 ] && [ -f "$root/output/mobile/PeakBot-Mobile-$MV-ios.ipa" ] \
    && [ -n "$il" ] && printf '%s' "$il" | grep -qF -- '--export-method app-store-connect' \
    && ! printf '%s' "$il" | grep -qF -- '--no-sign'; then
    ok "A07 build-ios signed mode still uses --export-method app-store-connect, no --no-sign"
else
    bad "A07 build-ios signed mode still uses --export-method app-store-connect, no --no-sign (rc=$BIOS_RC: $(printf '%s' "$BIOS_OUT" | head -1))"
fi
unset TEAM

# A08–A10: the produced IPA is checked in unsigned mode. Team is set so
# these fail for the RIGHT reason if a check is missing (not the team
# gate): a missing check means rc=0.
ARGS="--unsigned"; TEAM="T1234567890"
FX="$D/fixtures/signed.kv"
run_bios
if [ "$BIOS_RC" -ne 0 ]; then
    ok "A08 build-ios --unsigned rejects a signed IPA (_CodeSignature present)"
else
    bad "A08 build-ios --unsigned rejects a signed IPA (_CodeSignature present) (rc=0 — no signature check)"
fi
FX="$D/fixtures/wrong-bundle.kv"
run_bios
if [ "$BIOS_RC" -ne 0 ]; then
    ok "A09 build-ios --unsigned rejects a wrong bundle id (≠ sh.shifu.mobile)"
else
    bad "A09 build-ios --unsigned rejects a wrong bundle id (≠ sh.shifu.mobile) (rc=0 — no bundle check)"
fi
FX="$D/fixtures/wrong-version.kv"
run_bios
if [ "$BIOS_RC" -ne 0 ]; then
    ok "A10 build-ios --unsigned rejects a short version ≠ tauri.conf.json ($MV)"
else
    bad "A10 build-ios --unsigned rejects a short version ≠ tauri.conf.json ($MV) (rc=0 — no version check)"
fi
unset FX

# ══ B: sidestore-source.sh — the pure generator ════════════════════════════

if [ ! -f "$GS" ]; then
    bad "B00 mobile/scripts/sidestore-source.sh exists"
else
    # B01: the strict published SideStore schema minimal shape.
    mkent b01
    mkdir -p "$E/0.31.0"
    printf '{"version":"0.31.0","date":"2026-12-01","size":1234567}\n' > "$E/0.31.0/entry.json"
    run_gen "$E" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        bad "B01 generator: exact source shape (top keys name/identifier/sourceURL/apps) (rc=$GEN_RC: $(printf '%s' "$GEN_OUT" | head -1))"
    else
        t=1; why=""
        k=$(printf '%s' "$GEN_OUT" | jq -c 'keys')
        [ "$k" = '["apps","identifier","name","sourceURL"]' ] || { t=0; why="${why}${why:+; }top keys $k"; }
        i=$(printf '%s' "$GEN_OUT" | jq -r '.identifier')
        [ "$i" = "sh.shifu.peakbot.source" ] || { t=0; why="${why}${why:+; }identifier $i"; }
        s=$(printf '%s' "$GEN_OUT" | jq -r '.sourceURL')
        [ "$s" = "$BASE/source.json" ] || { t=0; why="${why}${why:+; }sourceURL $s"; }
        n=$(printf '%s' "$GEN_OUT" | jq '.apps | length')
        [ "$n" = "1" ] || { t=0; why="${why}${why:+; }apps length $n"; }
        ak=$(printf '%s' "$GEN_OUT" | jq -c '.apps[0] | keys')
        [ "$ak" = '["bundleIdentifier","developerName","iconURL","localizedDescription","name","versions"]' ] \
            || { t=0; why="${why}${why:+; }app keys $ak"; }
        b=$(printf '%s' "$GEN_OUT" | jq -r '.apps[0].bundleIdentifier')
        [ "$b" = "sh.shifu.mobile" ] || { t=0; why="${why}${why:+; }bundleIdentifier $b"; }
        u=$(printf '%s' "$GEN_OUT" | jq -r '.apps[0].iconURL')
        [ "$u" = "$BASE/icon.png" ] || { t=0; why="${why}${why:+; }iconURL $u"; }
        for f in name developerName localizedDescription; do
            v=$(printf '%s' "$GEN_OUT" | jq -r ".apps[0].$f")
            { [ -n "$v" ] && [ "$v" != "null" ]; } || { t=0; why="${why}${why:+; }apps[0].$f empty"; }
        done
        if [ "$t" -eq 1 ]; then
            ok "B01 generator: exact source shape (top keys name/identifier/sourceURL/apps)"
        else
            bad "B01 generator: exact source shape ($why)"
        fi
    fi

    # B02: version objects carry version/date/downloadURL/size, and
    # minOSVersion ONLY when the entry has it. downloadURL is exactly
    # <base>/<v>/PeakBot-Mobile-<v>-ios-unsigned.ipa.
    mkent b02
    mkdir -p "$E/with-min" "$E/no-min"
    printf '{"version":"0.31.0","date":"2026-12-01","size":100,"minOSVersion":"17.0"}\n' > "$E/with-min/entry.json"
    printf '{"version":"0.30.0","date":"2026-06-01","size":99}\n' > "$E/no-min/entry.json"
    run_gen "$E" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        bad "B02 generator: version objects version/date/downloadURL/size (+minOSVersion only when present) (rc=$GEN_RC)"
    else
        t=1; why=""
        wk=$(printf '%s' "$GEN_OUT" | jq -c '.apps[0].versions[] | select(.version=="0.31.0") | keys')
        [ "$wk" = '["date","downloadURL","minOSVersion","size","version"]' ] || { t=0; why="${why}${why:+; }with-minOSVersion keys $wk"; }
        nk=$(printf '%s' "$GEN_OUT" | jq -c '.apps[0].versions[] | select(.version=="0.30.0") | keys')
        [ "$nk" = '["date","downloadURL","size","version"]' ] || { t=0; why="${why}${why:+; }no-minOSVersion keys $nk"; }
        du=$(printf '%s' "$GEN_OUT" | jq -r '.apps[0].versions[] | select(.version=="0.31.0") | .downloadURL')
        [ "$du" = "$BASE/0.31.0/PeakBot-Mobile-0.31.0-ios-unsigned.ipa" ] || { t=0; why="${why}${why:+; }downloadURL $du"; }
        if [ "$t" -eq 1 ]; then
            ok "B02 generator: version objects version/date/downloadURL/size (+minOSVersion only when present)"
        else
            bad "B02 generator: version objects ($why)"
        fi
    fi

    # B03: numeric semver DESCENDING — jq string sort would give 0.9.0 >
    # 0.30.0, so the contract demands a numeric split sort.
    mkent b03
    for v in 0.9.0 0.10.0 0.30.0; do
        mkdir -p "$E/$v"
        printf '{"version":"%s","date":"2026-01-01","size":1}\n' "$v" > "$E/$v/entry.json"
    done
    run_gen "$E" "$BASE"
    order=$(printf '%s' "$GEN_OUT" | jq -r '.apps[0].versions[].version' 2>/dev/null | tr '\n' ',')
    if [ "$GEN_RC" -eq 0 ] && [ "$order" = "0.30.0,0.10.0,0.9.0," ]; then
        ok "B03 generator: versions sort numeric-semver descending (0.30.0 > 0.10.0 > 0.9.0)"
    else
        bad "B03 generator: versions sort numeric-semver descending (rc=$GEN_RC, order=${order:-<none>})"
    fi

    # B04: CONTRACT CHOICE — prerelease entries are EXCLUDED silently
    # (never in source.json, no error): the workflow only publishes stable
    # tags, and a hand-pushed rc must not break the whole source.
    mkent b04
    mkdir -p "$E/stable" "$E/rc"
    printf '{"version":"0.31.0","date":"2026-12-01","size":1}\n' > "$E/stable/entry.json"
    printf '{"version":"0.31.0-rc.1","date":"2026-11-01","size":1}\n' > "$E/rc/entry.json"
    run_gen "$E" "$BASE"
    vers=$(printf '%s' "$GEN_OUT" | jq -r '.apps[0].versions[].version' 2>/dev/null | tr '\n' ',')
    if [ "$GEN_RC" -eq 0 ] && [ "$vers" = "0.31.0," ]; then
        ok "B04 generator: prerelease entries are excluded, not rejected (0.31.0-rc.1 never appears)"
    else
        bad "B04 generator: prerelease entries are excluded, not rejected (rc=$GEN_RC, versions=${vers:-<none>})"
    fi

    # B05/B06: malformed versions are rejected (error, not silent skip).
    mkent b05; mkdir -p "$E/x"
    printf '{"version":"banana","date":"2026-01-01","size":1}\n' > "$E/x/entry.json"
    run_gen "$E" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        ok "B05 generator: malformed version rejected (banana)"
    else
        bad "B05 generator: malformed version rejected (banana) (rc=0)"
    fi
    mkent b06; mkdir -p "$E/x"
    printf '{"version":"0.31","date":"2026-01-01","size":1}\n' > "$E/x/entry.json"
    run_gen "$E" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        ok "B06 generator: short version rejected (0.31 — stable X.Y.Z only)"
    else
        bad "B06 generator: short version rejected (0.31 — stable X.Y.Z only) (rc=0)"
    fi

    # B07: malformed dates rejected.
    mkent b07; mkdir -p "$E/x"
    printf '{"version":"0.31.0","date":"yesterday","size":1}\n' > "$E/x/entry.json"
    run_gen "$E" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        ok "B07 generator: malformed date rejected (yesterday)"
    else
        bad "B07 generator: malformed date rejected (yesterday) (rc=0)"
    fi
    mkent b07b; mkdir -p "$E/x"
    printf '{"version":"0.31.0","date":"2026-13-01","size":1}\n' > "$E/x/entry.json"
    run_gen "$E" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        ok "B07b generator: impossible month rejected (2026-13-01)"
    else
        bad "B07b generator: impossible month rejected (2026-13-01) (rc=0)"
    fi

    # B08: bad sizes rejected (non-numeric and missing).
    mkent b08; mkdir -p "$E/x"
    printf '{"version":"0.31.0","date":"2026-01-01","size":"abc"}\n' > "$E/x/entry.json"
    run_gen "$E" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        ok "B08 generator: non-numeric size rejected"
    else
        bad "B08 generator: non-numeric size rejected (rc=0)"
    fi
    mkent b08b; mkdir -p "$E/x"
    printf '{"version":"0.31.0","date":"2026-01-01"}\n' > "$E/x/entry.json"
    run_gen "$E" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        ok "B08b generator: missing size rejected"
    else
        bad "B08b generator: missing size rejected (rc=0)"
    fi

    # B09: duplicate versions rejected.
    mkent b09; mkdir -p "$E/a" "$E/b"
    printf '{"version":"0.31.0","date":"2026-01-01","size":1}\n' > "$E/a/entry.json"
    printf '{"version":"0.31.0","date":"2026-02-01","size":2}\n' > "$E/b/entry.json"
    run_gen "$E" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        ok "B09 generator: duplicate versions rejected"
    else
        bad "B09 generator: duplicate versions rejected (rc=0)"
    fi

    # B10/B11: missing and empty entries dirs rejected.
    run_gen "$D/ent-does-not-exist" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        ok "B10 generator: missing entries dir rejected"
    else
        bad "B10 generator: missing entries dir rejected (rc=0)"
    fi
    mkent b11
    run_gen "$E" "$BASE"
    if [ "$GEN_RC" -ne 0 ]; then
        ok "B11 generator: empty entries dir rejected"
    else
        bad "B11 generator: empty entries dir rejected (rc=0)"
    fi

    # B12: NO V2 fields — the published schema minimal shape carries no
    # permission/category/buildVersion/sha256.
    mkent b12; mkdir -p "$E/x"
    printf '{"version":"0.31.0","date":"2026-01-01","size":1}\n' > "$E/x/entry.json"
    run_gen "$E" "$BASE"
    v2=""
    for f in permission category buildVersion sha256; do
        printf '%s' "$GEN_OUT" | grep -qF "\"$f\"" && v2="$v2 $f"
    done
    if [ "$GEN_RC" -eq 0 ] && [ -z "$v2" ]; then
        ok "B12 generator: no V2 fields (permission/category/buildVersion/sha256 absent)"
    else
        bad "B12 generator: no V2 fields (rc=$GEN_RC, found:$v2)"
    fi

    # B13: determinism — two runs over the SAME entries are byte-identical,
    # and two entries roots holding the SAME entries in DIFFERENT creation
    # order produce byte-identical output (no filesystem-order leakage).
    mkent b13; mkdir -p "$E/x" "$E/x2"
    printf '{"version":"0.31.0","date":"2026-01-01","size":1}\n' > "$E/x/entry.json"
    printf '{"version":"0.30.0","date":"2026-01-01","size":2}\n' > "$E/x2/entry.json"
    run_gen "$E" "$BASE"; out1=$GEN_OUT
    run_gen "$E" "$BASE"; out2=$GEN_OUT
    mkent b13b
    mkdir -p "$E/x2" "$E/x"
    printf '{"version":"0.30.0","date":"2026-01-01","size":2}\n' > "$E/x2/entry.json"
    printf '{"version":"0.31.0","date":"2026-01-01","size":1}\n' > "$E/x/entry.json"
    run_gen "$E" "$BASE"; out3=$GEN_OUT
    if [ "$out1" = "$out2" ] && [ "$out1" = "$out3" ]; then
        ok "B13 generator: repeated runs byte-identical, independent of entry creation order"
    else
        bad "B13 generator: repeated runs byte-identical, independent of entry creation order"
    fi
fi

# ══ C: publish-sidestore.sh — the CI-only publisher ════════════════════════

if [ ! -f "$PS" ]; then
    bad "C00 mobile/scripts/publish-sidestore.sh exists"
else
    # C01: CI-only — an unset (or false) CI fails before any rclone call.
    PUB_CI_UNSET=1
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    if [ "$PUB_RC" -ne 0 ] && [ ! -s "$D/rclone.log" ] \
        && printf '%s' "$PUB_OUT" | grep -qi 'CI'; then
        ok "C01 publisher: CI unset → fails, names CI, zero rclone calls"
    else
        bad "C01 publisher: CI unset → fails, names CI, zero rclone calls (rc=$PUB_RC: $(printf '%s' "$PUB_OUT" | head -1))"
    fi
    PUB_CI=false
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    if [ "$PUB_RC" -ne 0 ] && [ ! -s "$D/rclone.log" ]; then
        ok "C01b publisher: CI=false → fails before rclone"
    else
        bad "C01b publisher: CI=false → fails before rclone (rc=$PUB_RC)"
    fi
    unset PUB_CI_UNSET PUB_CI

    # C02: bad tags rejected before any rclone call.
    t=1; why=""
    for bad_tag in banana 0.31 0.31.0-rc.1 ""; do
        run_pub --tag "$bad_tag" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
        if [ "$PUB_RC" -eq 0 ] || [ -s "$D/rclone.log" ]; then
            t=0; why="${why}${why:+; }tag '$bad_tag' rc=$PUB_RC"
        fi
    done
    if [ "$t" -eq 1 ]; then
        ok "C02 publisher: bad tags rejected before rclone (banana / 0.31 / 0.31.0-rc.1 / empty)"
    else
        bad "C02 publisher: bad tags rejected before rclone ($why)"
    fi

    # C03: bad dates rejected before any rclone call.
    t=1; why=""
    for bad_date in yesterday 2026-13-01 2026-1-3 2026-12-13T00:00 ""; do
        run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date "$bad_date"
        if [ "$PUB_RC" -eq 0 ] || [ -s "$D/rclone.log" ]; then
            t=0; why="${why}${why:+; }date '$bad_date' rc=$PUB_RC"
        fi
    done
    if [ "$t" -eq 1 ]; then
        ok "C03 publisher: bad dates rejected before rclone (yesterday / 2026-13-01 / 2026-1-3 / ISO-datetime / empty)"
    else
        bad "C03 publisher: bad dates rejected before rclone ($why)"
    fi

    # C04: missing required flags rejected.
    t=1; why=""
    run_pub
    { [ "$PUB_RC" -ne 0 ]; } || { t=0; why="${why} no-args;"; }
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa"
    { [ "$PUB_RC" -ne 0 ]; } || { t=0; why="${why} no --date;"; }
    run_pub --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    { [ "$PUB_RC" -ne 0 ]; } || { t=0; why="${why} no --tag;"; }
    if [ "$t" -eq 1 ]; then
        ok "C04 publisher: missing required flags rejected (--tag/--ipa/--date)"
    else
        bad "C04 publisher: missing required flags rejected ($why)"
    fi

    # C05–C09: the ACTUAL IPA is validated before any rclone call.
    validate_fails_before_rclone() { # $1 = fixture ipa name, $2 = test name
        run_pub --tag "$MV" --ipa "$D/ipas/$1.ipa" --date 2026-12-13
        if [ "$PUB_RC" -ne 0 ] && [ ! -s "$D/rclone.log" ]; then
            ok "$2"
        else
            bad "$2 (rc=$PUB_RC, rclone log lines=$(wc -l < "$D/rclone.log" 2>/dev/null || echo 0))"
        fi
    }
    validate_fails_before_rclone wrong-bundle  "C05 publisher: wrong bundle id fails before rclone"
    validate_fails_before_rclone wrong-version "C06 publisher: short version ≠ TAG fails before rclone"
    UNZIP_FAIL=badzip; export UNZIP_FAIL
    validate_fails_before_rclone badzip        "C09 publisher: invalid zip fails before rclone"
    unset UNZIP_FAIL
    run_pub --tag "$MV" --ipa "$D/ipas/zero.ipa" --date 2026-12-13
    if [ "$PUB_RC" -ne 0 ] && [ ! -s "$D/rclone.log" ]; then
        ok "C08 publisher: zero-size IPA fails before rclone"
    else
        bad "C08 publisher: zero-size IPA fails before rclone (rc=$PUB_RC)"
    fi
    # C07: a signed artifact is rejected (the publisher needs the unsigned
    # .ipa — _CodeSignature / embedded.mobileprovision must be absent).
    run_pub --tag "$MV" --ipa "$D/ipas/signed.ipa" --date 2026-12-13
    if [ "$PUB_RC" -ne 0 ] && [ ! -s "$D/rclone.log" ]; then
        ok "C07 publisher: signed artifact (_CodeSignature present) fails before rclone"
    else
        bad "C07 publisher: signed artifact (_CodeSignature present) fails before rclone (rc=$PUB_RC)"
    fi

    # C10–C13: happy path — order, immutability flags, headers, keys.
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    if [ "$PUB_RC" -eq 0 ]; then
        ok "C10 publisher: happy path exits 0"
    else
        bad "C10 publisher: happy path exits 0 (rc=$PUB_RC: $(printf '%s' "$PUB_OUT" | head -1))"
    fi
    dsts=$(rc_dsts)
    want="shifu:shifu/peakbot/sidestore/$MV/$IPA_NAME
shifu:shifu/peakbot/sidestore/$MV/SHA256SUMS
shifu:shifu/peakbot/sidestore/$MV/entry.json
shifu:shifu/peakbot/sidestore/icon.png
shifu:shifu/peakbot/sidestore/source.json"
    if [ "$dsts" = "$want" ]; then
        ok "C11 publisher: upload order IPA → SHA256SUMS → entry.json → icon.png → source.json (derived)"
    else
        bad "C11 publisher: upload order IPA → SHA256SUMS → entry.json → icon.png → source.json (derived) (got: $(printf '%s' "$dsts" | tr '\n' '|'))"
    fi
    t=1; why=""
    for i in 1 2 3; do
        line=$(grep -E '^copyto ' "$D/rclone.log" | sed -n "${i}p")
        printf '%s' "$line" | grep -qF -- '--immutable' || { t=0; why="${why}${why:+; }copy #$i lacks --immutable"; }
    done
    for i in 4 5; do
        line=$(grep -E '^copyto ' "$D/rclone.log" | sed -n "${i}p")
        printf '%s' "$line" | grep -qF -- '--immutable' && { t=0; why="${why}${why:+; }copy #$i is immutable but must be mutable"; }
    done
    if [ "$t" -eq 1 ]; then
        ok "C12 publisher: ipa/SHA256SUMS/entry.json immutable; icon.png/source.json mutable"
    else
        bad "C12 publisher: immutability flags ($why)"
    fi
    last=$(grep -E '^copyto ' "$D/rclone.log" | tail -n 1)
    if printf '%s' "$last" | grep -qF 'application/json'; then
        ok "C13 publisher: source.json upload carries Content-Type: application/json (and is LAST)"
    else
        bad "C13 publisher: source.json upload carries Content-Type: application/json (last copyto: ${last:-<none>})"
    fi

    # C14: every destination lives under peakbot/sidestore/ — the existing
    # peakbot/<v>/ release prefix and latest.json are untouched.
    stray=$(rc_dsts | grep -cvF 'shifu:shifu/peakbot/sidestore/' || true)
    if [ "$stray" = "0" ] && [ -n "$dsts" ]; then
        ok "C14 publisher: every destination is under peakbot/sidestore/ (release prefix + latest.json untouched)"
    else
        bad "C14 publisher: every destination is under peakbot/sidestore/ ($stray stray destination(s))"
    fi

    # C15: same immutable version, DIFFERENT bytes → fails loudly.
    printf 'stale bytes\n' > "$D/shifu/peakbot/sidestore/$MV/$IPA_NAME"
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    if [ "$PUB_RC" -ne 0 ] && printf '%s' "$PUB_OUT" | grep -qiE 'immutable|conflict|mismatch'; then
        ok "C15 publisher: same version with different bytes fails loudly (immutable conflict)"
    else
        bad "C15 publisher: same version with different bytes fails loudly (rc=$PUB_RC: $(printf '%s' "$PUB_OUT" | head -1))"
    fi
    # C16: same version, IDENTICAL bytes → idempotent no-op success.
    rm -f "$D/shifu/peakbot/sidestore/$MV/$IPA_NAME"
    cp "$D/ipas/unsigned-ok.ipa" "$D/shifu/peakbot/sidestore/$MV/$IPA_NAME"
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    if [ "$PUB_RC" -eq 0 ]; then
        ok "C16 publisher: same version with identical bytes is an idempotent success"
    else
        bad "C16 publisher: same version with identical bytes is an idempotent success (rc=$PUB_RC: $(printf '%s' "$PUB_OUT" | head -1))"
    fi

    # C17: source.json is DERIVED FROM THE REMOTE ENTRY SET — a pre-seeded
    # 0.30.0 entry (published by an earlier run) appears in the derived
    # source below the new 0.31.0, proving no read-merge-write of a local
    # source and no single-entry source.
    rm -rf "$D/shifu/peakbot/sidestore"
    mkdir -p "$D/shifu/peakbot/sidestore/0.30.0"
    printf '{"version":"0.30.0","date":"2026-06-01","size":42}\n' > "$D/shifu/peakbot/sidestore/0.30.0/entry.json"
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    srcf="$D/shifu/peakbot/sidestore/source.json"
    vers=$(jq -r '.apps[0].versions[].version' "$srcf" 2>/dev/null | tr '\n' ',')
    if [ "$PUB_RC" -eq 0 ] && [ "$vers" = "$MV,0.30.0," ]; then
        ok "C17 publisher: source.json derived from the REMOTE entry set (seeded 0.30.0 appears below $MV)"
    else
        bad "C17 publisher: source.json derived from the REMOTE entry set (rc=$PUB_RC, versions=${vers:-<none>})"
    fi

    # C18: public verification — the IPA and source.json URLs are fetched
    # over the public URL after upload.
    rm -rf "$D/shifu/peakbot/sidestore"
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    t=1; why=""
    grep -qF "$BASE/$MV/$IPA_NAME" "$D/curl.log" 2>/dev/null || { t=0; why="${why}${why:+; }no public IPA fetch"; }
    grep -qF "$BASE/source.json" "$D/curl.log" 2>/dev/null || { t=0; why="${why}${why:+; }no public source.json fetch"; }
    if [ "$PUB_RC" -eq 0 ] && [ "$t" -eq 1 ]; then
        ok "C18 publisher: public IPA and source.json verified over the public URL"
    else
        bad "C18 publisher: public IPA and source.json verified over the public URL (rc=$PUB_RC$why)"
    fi

    # C19: default SIDESTORE_BASE_URL is the public shifu bucket path.
    PUB_BASE_UNSET=1
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    unset PUB_BASE_UNSET
    if [ "$PUB_RC" -eq 0 ] && grep -qF "$BASE/source.json" "$D/curl.log" 2>/dev/null; then
        ok "C19 publisher: SIDESTORE_BASE_URL defaults to $BASE"
    else
        bad "C19 publisher: SIDESTORE_BASE_URL defaults to $BASE (rc=$PUB_RC)"
    fi

    # C20: verification failure is fatal after BOUNDED retries (≥2 attempts,
    # ≤6 — an infinite retry loop would hang the suite; a single attempt
    # would not be a retry contract).
    CURL_FAIL_ALL=1; export CURL_FAIL_ALL
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    unset CURL_FAIL_ALL
    tries=$(grep -cF "$BASE/$MV/$IPA_NAME" "$D/curl.log" 2>/dev/null || true)
    if [ "$PUB_RC" -ne 0 ] && [ -n "$tries" ] && [ "$tries" -ge 2 ] && [ "$tries" -le 6 ]; then
        ok "C20 publisher: verification failure fatal after bounded retries ($tries attempts)"
    else
        bad "C20 publisher: verification failure fatal after bounded retries (rc=$PUB_RC, attempts=${tries:-0})"
    fi

    # C21: secrets are env-only — the S3 secret never reaches rclone argv
    # (the RCLONE_CONFIG_* env carries it) nor the publisher's stdout.
    rm -f "$D/rclone.log"
    run_pub --tag "$MV" --ipa "$D/ipas/unsigned-ok.ipa" --date 2026-12-13
    if grep -qF 'shu-secret-xyz' "$D/rclone.log" 2>/dev/null; then
        bad "C21 publisher: S3 secret leaked into rclone argv"
    elif printf '%s' "$PUB_OUT" | grep -qF 'shu-secret-xyz'; then
        bad "C21 publisher: S3 secret leaked into stdout/stderr"
    else
        ok "C21 publisher: secrets env-only (never in rclone argv, never in stdout)"
    fi

    # C22: no deletes/sync/rollback — every rclone subcommand is
    # copyto/lsf/cat (the fake exits 1 on anything else anyway).
    stray=$(grep -vE '^(copyto|lsf|cat)( |$)' "$D/rclone.log" 2>/dev/null | wc -l | tr -d ' ')
    if [ "$stray" = "0" ]; then
        ok "C22 publisher: no delete/sync/rollback rclone subcommands"
    else
        bad "C22 publisher: no delete/sync/rollback rclone subcommands ($stray unexpected line(s))"
    fi

    # C23: static guards — the publisher is git-free and does NOT read
    # tauri.conf.json (the tag IS the version; the IPA is the truth).
    grep_bad_re "C23 publisher: git-free (no live git invocation)" '^[[:space:]]*git[[:space:]]' "$PS"
    grep_bad "C23 publisher: does not read tauri.conf.json" "tauri.conf.json" "$PS"
fi

# ══ D: .gitea/workflows/ios.yml ════════════════════════════════════════════

if [ ! -f "$IW" ]; then
    bad "D01 .gitea/workflows/ios.yml exists"
else
    grep_ok_re "D02 ios.yml: push trigger tags ['[0-9]*']" "tags:.*\[0-9\]\*" "$IW"
    if grep -qF 'workflow_dispatch' "$IW"; then ok "D03 ios.yml: workflow_dispatch present"; else bad "D03 ios.yml: workflow_dispatch present"; fi
    grep_bad "D03b ios.yml: dispatch takes NO inputs" "inputs:" "$IW"
    grep_ok "D04 ios.yml: runs-on: macos" "runs-on: macos" "$IW"
    grep_bad "D04b ios.yml: never runs-on: dind" "runs-on: dind" "$IW"
    grep_ok "D05 ios.yml: timeout-minutes: 120" "timeout-minutes: 120" "$IW"
    if grep -qF 'sidestore-publish' "$IW" && grep -qF 'cancel-in-progress: false' "$IW"; then
        ok "D06 ios.yml: concurrency group sidestore-publish, cancel-in-progress: false"
    else
        bad "D06 ios.yml: concurrency group sidestore-publish, cancel-in-progress: false"
    fi

    # D07: RC tags skip BEFORE build and publish (line-order contract).
    rc_line=$(grep -nE '\*-\*\)|TAG#\*-' "$IW" 2>/dev/null | head -n 1 | cut -d: -f1)
    bld_line=$(grep -nF 'mobile-ios-unsigned' "$IW" 2>/dev/null | head -n 1 | cut -d: -f1)
    pub_line=$(grep -nF 'publish-sidestore.sh' "$IW" 2>/dev/null | head -n 1 | cut -d: -f1)
    if [ -n "$rc_line" ] && [ -n "$bld_line" ] && [ -n "$pub_line" ] \
        && [ "$rc_line" -lt "$bld_line" ] && [ "$rc_line" -lt "$pub_line" ]; then
        ok "D07 ios.yml: RC tags skipped before build and publish (line order)"
    else
        bad "D07 ios.yml: RC tags skipped before build and publish (rc=$rc_line build=$bld_line publish=$pub_line)"
    fi

    grep_ok "D08 ios.yml: tag push sets TAG=\$GITHUB_REF_NAME" "GITHUB_REF_NAME" "$IW"
    grep_ok "D09 ios.yml: dispatch reads TAG from mobile/src-tauri/tauri.conf.json" "tauri.conf.json" "$IW"
    grep_ok "D10 ios.yml: dispatch requires refs/tags/\$TAG to exist" "refs/tags/" "$IW"
    grep_ok_re "D11 ios.yml: publish date from the tag commit (git log/show --format=…%c…)" "(git (log|show)).*--format=[^ ]*%c" "$IW"
    grep_bad_re "D11b ios.yml: no \$(date …) wall-clock date" 'DATE.*\$\(date' "$IW"

    pcount=$(grep -cF 'publish-sidestore.sh' "$IW" 2>/dev/null || true)
    if [ "$pcount" = "1" ]; then
        ok "D12 ios.yml: exactly one publish-sidestore.sh call"
    else
        bad "D12 ios.yml: exactly one publish-sidestore.sh call (found $pcount)"
    fi

    grep_bad "D13 ios.yml: no 'make release'" "make release" "$IW"
    grep_bad "D13b ios.yml: no Gitea release API call" "/releases/" "$IW"
    grep_bad "D13c ios.yml: no signing secrets (TAURI_SIGNING)" "TAURI_SIGNING" "$IW"

    # D14: the canonical public IPA is checked BEFORE the build step — a
    # retry after a source-publish failure reuses the existing bytes
    # instead of rebuilding (fresh bytes would break the immutable copy).
    chk_line=$(grep -nF 'ios-unsigned.ipa' "$IW" 2>/dev/null | head -n 1 | cut -d: -f1)
    if [ -n "$chk_line" ] && [ -n "$bld_line" ] && [ "$chk_line" -lt "$bld_line" ]; then
        ok "D14 ios.yml: canonical public IPA checked before the build (retry reuses existing bytes)"
    else
        bad "D14 ios.yml: canonical public IPA checked before the build (chk=$chk_line build=$bld_line)"
    fi
    grep_ok "D15 ios.yml: absent IPA → make mobile-ios-unsigned" "make mobile-ios-unsigned" "$IW"

    # D16/D16b: the dispatch-vs-tag-push branch must be keyed on
    # GITHUB_EVENT_NAME (set in every Gitea Actions run) and must NOT
    # depend on GITHUB_REF_TYPE (a runner that leaves it unset would
    # silently take the dispatch path on a tag push).
    live_iw=$(grep -v '^[[:space:]]*#' "$IW" 2>/dev/null)
    if printf '%s' "$live_iw" | grep -F 'GITHUB_EVENT_NAME' | grep -qF 'workflow_dispatch'; then
        ok "D16 ios.yml: dispatch vs tag push keyed on GITHUB_EVENT_NAME = workflow_dispatch"
    else
        bad "D16 ios.yml: dispatch vs tag push keyed on GITHUB_EVENT_NAME = workflow_dispatch (no live line names both)"
    fi
    if printf '%s' "$live_iw" | grep -qF 'GITHUB_REF_TYPE'; then
        bad "D16b ios.yml: no live dependency on GITHUB_REF_TYPE"
    else
        ok "D16b ios.yml: no live dependency on GITHUB_REF_TYPE"
    fi

    # D17: the named tool-preflight step must explicitly cover EVERY tool
    # the lane actually needs, not just the publish-side ones. cargo
    # (tauri ios build), xcodebuild/unzip/plutil (build-ios.sh), cmp (the
    # publisher's byte comparison), sha256sum-or-shasum (SHA256SUMS).
    # build-ios.sh already asserts the pinned xcodebuild version, but the
    # workflow names the whole toolset anyway — that check is pinned here
    # regardless of the build-script assertion.
    tools_block=$(awk '/^[[:space:]]*- name:.*[Tt]ools/{f=1;next} f && /^[[:space:]]*- name:/{f=0} f' "$IW")
    live_tools=$(printf '%s\n' "$tools_block" | grep -v '^[[:space:]]*#')
    if [ -z "$tools_block" ]; then
        bad "D17 ios.yml: tool preflight step exists (no step name matches *tools*)"
    elif ! printf '%s' "$live_tools" | grep -qF 'command -v'; then
        bad "D17 ios.yml: tool preflight actually checks the tools (no live 'command -v' in the tools step)"
    else
        t=1; why=""
        for tool in make curl jq git npm rclone cargo xcodebuild unzip plutil cmp; do
            printf '%s' "$live_tools" | grep -qF -- "$tool" || { t=0; why="${why}${why:+ }$tool"; }
        done
        printf '%s' "$live_tools" | grep -qE 'sha256sum|shasum' || { t=0; why="${why}${why:+ }sha256sum|shasum"; }
        if [ "$t" -eq 1 ]; then
            ok "D17 ios.yml: tool preflight covers the whole lane's toolset (make curl jq git npm rclone cargo xcodebuild unzip plutil cmp + sha256sum|shasum)"
        else
            bad "D17 ios.yml: tool preflight covers the whole lane's toolset (missing in the tools step:$why)"
        fi
    fi

    # D18: the instance-scoped runner starts with an EMPTY workspace
    # (run1396/job1468: the dispatch path sed-reads
    # mobile/src-tauri/tauri.conf.json before any checkout and died
    # there). The lane needs a full-enough checkout BEFORE every
    # repo-file read, build, and publish step:
    #   * actions/checkout@v4 — the repo convention for the JS action
    #     (it needs node on the runner; the macOS runner ships it);
    #   * fetch-depth: 0 — Resolve-TAG fetches refs/tags/$TAG and reads
    #     the tag commit's date, so the default shallow depth breaks it;
    #   * persist-credentials: false — the lane never git-pushes
    #     (publish goes to S3), so no token persists into .git/config.
    # Probe LIVE lines only (full-line comments stripped, line numbers
    # kept): a comment mentioning tauri.conf.json must not count as a
    # repo-file read.
    live_n=$(grep -nv '^[[:space:]]*#' "$IW" 2>/dev/null)
    co_line=$(printf '%s\n' "$live_n" | grep -F 'uses: actions/checkout@' | head -n 1 | cut -d: -f1)
    if [ -z "$co_line" ]; then
        bad "D18 ios.yml: a checkout step exists before any repo-file read/build/publish (no 'uses: actions/checkout@' in the workflow)"
    elif ! grep -qF 'actions/checkout@v4' "$IW"; then
        bad "D18 ios.yml: checkout uses the repo-convention version actions/checkout@v4"
    else
        d18_ok=1; d18_why=""
        # line-order: the checkout precedes the tauri.conf.json read,
        # the build, and the publish call (the three repo-file consumers).
        tauri_line=$(printf '%s\n' "$live_n" | grep -F 'mobile/src-tauri/tauri.conf.json' | head -n 1 | cut -d: -f1)
        if [ -z "$tauri_line" ] || [ "$co_line" -ge "$tauri_line" ]; then
            d18_ok=0; d18_why="${d18_why}order(tauri.conf.json co=$co_line tauri=$tauri_line)"
        fi
        bld_live=$(printf '%s\n' "$live_n" | grep -F 'mobile-ios-unsigned' | head -n 1 | cut -d: -f1)
        if [ -n "$bld_live" ] && [ "$co_line" -ge "$bld_live" ]; then
            d18_ok=0; d18_why="${d18_why}order(build)"
        fi
        pub_live=$(printf '%s\n' "$live_n" | grep -F 'publish-sidestore.sh' | head -n 1 | cut -d: -f1)
        if [ -n "$pub_live" ] && [ "$co_line" -ge "$pub_live" ]; then
            d18_ok=0; d18_why="${d18_why}order(publish)"
        fi
        # enoughness: full history + tags, no persisted credential.
        printf '%s\n' "$live_iw" | grep -qE 'fetch-depth:[[:space:]]*0' \
            || { d18_ok=0; d18_why="${d18_why}fetch-depth:0"; }
        printf '%s\n' "$live_iw" | grep -qE 'persist-credentials:[[:space:]]*false' \
            || { d18_ok=0; d18_why="${d18_why}persist-credentials:false"; }
        if [ "$d18_ok" -eq 1 ]; then
            ok "D18 ios.yml: actions/checkout@v4 (fetch-depth:0, persist-credentials:false) precedes every repo-file read/build/publish"
        else
            bad "D18 ios.yml: full-enough checkout before first repo-file read (offending:$d18_why)"
        fi
    fi

    # D19: the build consumes the TRIGGERING/WORKSPACE ref checkout@v4
    # placed — a tag push lands on its tag THERE, a dispatch builds its
    # selected branch — and Resolve never switches the tree to $TAG.
    # run1397/job1469: a `git checkout --detach FETCH_HEAD` in Resolve
    # moved the workspace onto the tag 0.31.0 tree, whose Makefile
    # predated mobile-ios-unsigned — the build died on the missing target.
    # $TAG survives as publication identity/date ONLY. Probe LIVE lines
    # (full-line comments stripped): a comment naming the dead detach must
    # not satisfy the contract.
    if printf '%s' "$live_iw" | grep -qE 'git[[:space:]]+checkout'; then
        bad "D19 ios.yml: build runs on the triggering/workspace ref — no live 'git checkout' switches the tree to \$TAG (Resolve must not detach onto the tag)"
    else
        ok "D19 ios.yml: build runs on the triggering/workspace ref (no live 'git checkout' — \$TAG selects identity/date, never the build tree)"
    fi

    # D20: the tag/date validation survives the de-detach — the publish
    # date is still read from the FETCHED TAG COMMIT (FETCH_HEAD), never
    # from the workspace HEAD (the dispatched branch's tree) and never
    # wall clock (D11b). Same FETCH_HEAD works for both paths: a tag push
    # fetches its own tag ref, a dispatch fetches refs/tags/$TAG and
    # fails loudly when it does not exist (D10).
    if printf '%s' "$live_iw" | grep -qE 'git[[:space:]]+log[[:space:]]+-1[[:space:]]+--format=%cI[[:space:]]+FETCH_HEAD'; then
        ok "D20 ios.yml: publish date from the fetched tag commit (FETCH_HEAD — tag identity/date validation kept after the de-detach)"
    else
        bad "D20 ios.yml: publish date from the fetched tag commit (no live 'git log -1 --format=%cI FETCH_HEAD' in the workflow)"
    fi

    # D21: private-dep auth BEFORE the build, delivered via the repo-proven
    # DEFAULT git-config location — $HOME/.gitconfig, written with
    # `git config --global` — NOT via env. run1399/job1471: cargo died on
    # the private perma-crypto git dep, no token wired. run1401/job1473:
    # the JOB-TEMPORARY GIT_CONFIG_GLOBAL env passed the early probe, yet
    # the git fetch inside the Xcode Rust phase STILL died on "could not
    # read Username" — Xcode's PhaseScriptExecution strips the step env
    # (GIT_CONFIG_GLOBAL, GIT_TERMINAL_PROMPT) before it hands cargo ->
    # git a process tree, so env is the ONE delivery channel that fails
    # here. git finds $HOME/.gitconfig BY PATH; no env can hide it. The
    # live `git config --global` wiring must precede the
    # `make mobile-ios-unsigned` line, and BOTH retired env-delivered
    # designs (GIT_CONFIG_GLOBAL, GIT_CONFIG_COUNT) must be gone from
    # live lines: the default-location design replaced them, not joined.
    d21_wire=$(printf '%s' "$live_iw" | grep -n 'git config --global' | head -n 1 | cut -d: -f1)
    d21_bld=$(printf '%s' "$live_iw" | grep -n 'make mobile-ios-unsigned' | head -n 1 | cut -d: -f1)
    d21_token=0
    printf '%s' "$live_iw" | grep -qF 'secrets.PERMA_CRYPTO_TOKEN' && d21_token=1
    d21_envleft=$(printf '%s' "$live_iw" | grep -cE 'GIT_CONFIG_(GLOBAL|COUNT)' || true)
    d21_order=""
    if [ -n "$d21_wire" ] && [ -n "$d21_bld" ] && [ "$d21_wire" -lt "$d21_bld" ]; then
        d21_order="${d21_wire}<${d21_bld}"
    fi
    if [ -n "$d21_order" ] && [ "$d21_token" = 1 ] && [ "$d21_envleft" = 0 ]; then
        ok "D21 ios.yml: private-dep auth via default \$HOME/.gitconfig rewrite (live 'git config --global' + PERMA_CRYPTO_TOKEN) wired before the build ($d21_order); env-delivered designs retired (no live GIT_CONFIG_GLOBAL/GIT_CONFIG_COUNT)"
    else
        bad "D21 ios.yml: private-dep auth wired before the build via \$HOME/.gitconfig (wire=${d21_wire:-none} order=${d21_order:-none} token=$d21_token env-leftover=$d21_envleft)"
    fi

    # D21b: the exact safe mechanism — the rewrite reuses ci.yml's PROVEN
    # convention, `git config --global url."https://x-access-token:<token>@…"
    # .insteadOf`, written into the DEFAULT location $HOME/.gitconfig, plus:
    #   * GIT_TERMINAL_PROMPT=0 as a SHELL-LOCAL export in the wiring step
    #     (a missing/rotated token fails the probe instead of hanging the
    #     build on a credential prompt — env beyond that step is both
    #     useless (Xcode strips it) and unchecked (nothing else runs git
    #     with it));
    #   * CARGO_NET_GIT_FETCH_WITH_CLI=true in the build env (cargo's own
    #     hint in job1471's log: libgit2 could not authenticate; the git
    #     CLI can — and that CLI reads the rewrite BY PATH, no env);
    #   * an EARLY `git ls-remote` auth probe at the locked Cargo.toml rev,
    #     before make, so a bad token costs seconds, not the whole Xcode
    #     build (run1399/1471/1472/1473 all died inside cargo's fetch).
    # Both retired env-delivered designs (GIT_CONFIG_COUNT/KEY_0/VALUE_0,
    # job-scoped GIT_CONFIG_GLOBAL) must be gone from live lines: this
    # design replaced them, not joined them.
    d21b_probe=$(printf '%s' "$live_iw" | grep -n 'git ls-remote' | head -n 1 | cut -d: -f1)
    d21b_order=""
    if [ -n "$d21b_probe" ] && [ -n "$d21_bld" ] && [ "$d21b_probe" -lt "$d21_bld" ]; then
        d21b_order="${d21b_probe}<${d21_bld}"
    fi
    if printf '%s' "$live_iw" | grep -qE 'git[[:space:]]+config[[:space:]]+--global' \
       && printf '%s' "$live_iw" | grep -qE 'url\."https://x-access-token:\$\{\{[[:space:]]*secrets\.PERMA_CRYPTO_TOKEN[[:space:]]*\}\}@git\.patchnotes\.com/ai-bots/perma-crypto"\.insteadOf' \
       && printf '%s' "$live_iw" | grep -qE 'export[[:space:]]+GIT_TERMINAL_PROMPT=0' \
       && printf '%s' "$live_iw" | grep -qE 'CARGO_NET_GIT_FETCH_WITH_CLI:.*true' \
       && [ -n "$d21b_order" ] \
       && ! printf '%s' "$live_iw" | grep -qE 'GIT_CONFIG_(COUNT|GLOBAL)'; then
        ok "D21b ios.yml: ci.yml-proven insteadOf rewrite into default \$HOME/.gitconfig + shell-local GIT_TERMINAL_PROMPT=0 + git-CLI fetch + early ls-remote probe at the locked rev ($d21b_order; env-delivered designs retired)"
    else
        bad "D21b ios.yml: insteadOf rewrite into \$HOME/.gitconfig + export GIT_TERMINAL_PROMPT=0 + CARGO_NET_GIT_FETCH_WITH_CLI + early ls-remote probe before make, no live GIT_CONFIG_* (probe=$d21b_probe order=${d21b_order:-none})"
    fi

    # D22: the $HOME/.gitconfig write is BOUNDED at both ends — the macOS
    # runner's HOME (/Users/gitea-runner) PERSISTS across runs, so the
    # token must not outlive the build. Bounded:
    #   * PRE-CLEAN: the wiring step `rm -f "$HOME/.gitconfig"` BEFORE
    #     `git config --global` — the dedicated runner keeps no persistent
    #     git settings, and pre-clean self-heals a stale/rotated token a
    #     prior hard crash left behind (its cleanup never ran);
    #   * GUARANTEED CLEANUP: an `if: always()` step immediately after the
    #     build and BEFORE publish (publish needs no auth — S3 via rclone)
    #     deletes $HOME/.gitconfig and asserts no credential file/token
    #     persists (the live `[ ! -e "$HOME/.gitconfig" ]` proof).
    # A bare `git config --global` with neither end is a contract failure.
    d22_rms=$(printf '%s' "$live_iw" | grep -n 'rm -f "$HOME/.gitconfig"' | cut -d: -f1)
    d22_pre=$(printf '%s\n' "$d22_rms" | head -n 1)
    d22_post=$(printf '%s\n' "$d22_rms" | tail -n 1)
    d22_pub=$(printf '%s' "$live_iw" | grep -n 'publish-sidestore.sh' | head -n 1 | cut -d: -f1)
    d22_ok=1; d22_why=""
    printf '%s' "$live_iw" | grep -qE 'git[[:space:]]+config[[:space:]]+--global' \
        || { d22_ok=0; d22_why="${d22_why:+$d22_why }global-write"; }
    if [ -z "$d22_pre" ] || { [ -n "$d21_wire" ] && [ "$d22_pre" -gt "$d21_wire" ]; }; then
        d22_ok=0; d22_why="${d22_why:+$d22_why }pre-clean-before-write(pre=${d22_pre:-none} wire=${d21_wire:-none})"
    fi
    if [ -z "$d22_post" ] || { [ -n "$d21_bld" ] && [ "$d22_post" -lt "$d21_bld" ]; }; then
        d22_ok=0; d22_why="${d22_why:+$d22_why }cleanup-after-build(post=${d22_post:-none} bld=${d21_bld:-none})"
    fi
    printf '%s' "$live_iw" | grep -qE 'if:[[:space:]]*always\(\)' \
        || { d22_ok=0; d22_why="${d22_why:+$d22_why }always"; }
    printf '%s' "$live_iw" | grep -qF '[ ! -e "$HOME/.gitconfig" ]' \
        || { d22_ok=0; d22_why="${d22_why:+$d22_why }no-persist-proof"; }
    if [ -n "$d22_post" ] && [ -n "$d22_pub" ] && [ "$d22_post" -gt "$d22_pub" ]; then
        d22_ok=0; d22_why="${d22_why:+$d22_why }cleanup-before-publish(post=$d22_post pub=$d22_pub)"
    fi
    if [ "$d22_ok" -eq 1 ]; then
        ok "D22 ios.yml: bounded \$HOME/.gitconfig lifecycle — pre-clean before the write + if:always() cleanup after the build, before publish, asserting no credential file/token persists"
    else
        bad "D22 ios.yml: bounded \$HOME/.gitconfig lifecycle (missing:$d22_why)"
    fi

    # D23: the macOS SideStore lane never resolves Consul-only DNS.
    # run1029/job1474: the lane consumed vars.SHIFU_S3_ENDPOINT =
    # http://minio.service.consul:9000 — a Consul-only name Axlotl (the
    # mac runner, 10.2.0.14) cannot resolve, so publish died. The lane's
    # env must carry its reachable endpoint as a LITERAL: http://<IP>:<port>
    # (10.1.0.20 = pi5-1, minio's current host — minio.nomad pins no node,
    # port 9000 static). The dind/release convention (vars.SHIFU_S3_ENDPOINT,
    # release.yml) stays UNCHANGED there — in-cluster lanes resolve Consul
    # DNS — so the vars form must be absent from THIS workflow's live lines.
    d23_ep=$(printf '%s' "$live_iw" | grep -E '^[[:space:]]*SHIFU_S3_ENDPOINT:' | head -n 1 | sed 's/^[[:space:]]*//')
    if printf '%s' "$d23_ep" | grep -qE '^SHIFU_S3_ENDPOINT:[[:space:]]*http://[0-9]+(\.[0-9]+){3}:[0-9]+$'; then
        ok "D23a ios.yml: SHIFU_S3_ENDPOINT is a literal reachable IP endpoint ($d23_ep)"
    else
        bad "D23a ios.yml: SHIFU_S3_ENDPOINT is a literal reachable IP endpoint (live line: '${d23_ep:-none}' — want http://<ip>:<port>)"
    fi
    if printf '%s' "$live_iw" | grep -qF 'vars.SHIFU_S3_ENDPOINT'; then
        bad "D23b ios.yml: no live vars.SHIFU_S3_ENDPOINT (Consul-only DNS is unresolvable on the mac runner — the lane needs the literal)"
    else
        ok "D23b ios.yml: macOS SideStore lane never uses Consul-only DNS (no live vars.SHIFU_S3_ENDPOINT)"
    fi
fi

# ══ E: Makefile ════════════════════════════════════════════════════════════

if grep -qE '^mobile-ios-unsigned[[:space:]]*:' "$MK" 2>/dev/null; then
    ok "E01 Makefile has a mobile-ios-unsigned: target"
else
    bad "E01 Makefile has a mobile-ios-unsigned: target"
fi
if sed -n '/^\.PHONY/,/[^\\]$/p' "$MK" 2>/dev/null | grep -qF 'mobile-ios-unsigned'; then
    ok "E02 mobile-ios-unsigned is in .PHONY"
else
    bad "E02 mobile-ios-unsigned is in .PHONY"
fi
if make help 2>/dev/null | grep -qF 'mobile-ios-unsigned'; then
    ok "E03 make help lists mobile-ios-unsigned"
else
    bad "E03 make help lists mobile-ios-unsigned"
fi
mn=$(make -n mobile-ios-unsigned 2>/dev/null)
if printf '%s' "$mn" | grep -qF 'mobile/scripts/build-ios.sh' && printf '%s' "$mn" | grep -qF -- '--unsigned'; then
    ok "E04 mobile-ios-unsigned recipe runs build-ios.sh --unsigned"
else
    bad "E04 mobile-ios-unsigned recipe runs build-ios.sh --unsigned (make -n: $(printf '%s' "$mn" | head -1))"
fi
# E05: RELEASE_ASSETS is untouched — still exactly 10 names, no .ipa.
# (latest.json is the one asset without $$v — matched separately.)
ASSET_RE='^[[:space:]]+(peakbot|PeakBot)[^ ]*\$\$v|^[[:space:]]+latest\.json([[:space:]]*\\)?$'
n=$(grep -cE "$ASSET_RE" "$MK" 2>/dev/null || true)
ipa=$(grep -E "$ASSET_RE" "$MK" 2>/dev/null | grep -cF '.ipa' || true)
if [ "$n" = "10" ] && [ "$ipa" = "0" ]; then
    ok "E05 RELEASE_ASSETS still exactly 10 names, no .ipa"
else
    bad "E05 RELEASE_ASSETS still exactly 10 names, no .ipa (found $n names, $ipa .ipa)"
fi

# ── verdict ────────────────────────────────────────────────────────────────

echo
echo "sidestore-contracts: $PASS passed, $FAIL failed"
if [ "$FAIL" -ne 0 ]; then
    printf 'failing checks:\n%s\n' "$FAILED"
    exit 1
fi
exit 0