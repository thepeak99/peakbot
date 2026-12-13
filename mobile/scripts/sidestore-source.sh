#!/bin/sh
#
# sidestore-source.sh — emit the PeakBot SideStore source.json (stdout).
#
# Usage: sidestore-source.sh <entries-dir> <base-url>
#
# <entries-dir> holds the published entries: any <entries-dir>/<dir>/entry.json
# ({"version","date","size"[,"minOSVersion"]}). Pure — no network, no git,
# no state: the remote entry set IS the input, so source.json is always
# derived, never merged. Deterministic: byte-identical for identical entries
# regardless of filesystem order.
#
# Contract (minimal published SideStore schema — nothing else):
#   top:  name / identifier / sourceURL / apps
#   app:  name / bundleIdentifier / developerName / localizedDescription /
#         iconURL / versions
#   ver:  version / date / downloadURL / size (+ minOSVersion only when the
#         entry carries it)
# Stable X.Y.Z versions sort NUMERICALLY descending; prerelease entries
# (0.31.0-rc.1) are excluded silently — a hand-pushed rc must not break the
# whole source. Malformed versions/dates/sizes are errors, not skips.

set -eu

[ $# -ge 2 ] || { echo "usage: $(basename "$0") <entries-dir> <base-url>" >&2; exit 1; }
entries=$1
base=$2
[ -d "$entries" ] || { echo "❌ entries dir not found: $entries" >&2; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "❌ jq is required" >&2; exit 1; }
base=${base%/}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Validate + normalize each entry to one ndjson line. Prereleases drop out
# silently; everything malformed fails the run.
find "$entries" -name entry.json -print | sort > "$tmp/list"
: > "$tmp/entries.ndjson"
while IFS= read -r f; do
  jq -c --arg base "$base" '
    (.version? // null) as $v
    | if $v == null then error("entry.json: missing version")
      elif ($v | test("^[0-9]+\\.[0-9]+\\.[0-9]+$")) then
        (.date? // "") as $d
        | if ($d | test("^[0-9]{4}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])$")) then
            (.size? // null) as $s
            | if ($s | type) == "number" then
                { version: $v, date: $d, size: $s,
                  downloadURL: ($base + "/" + $v
                                + "/PeakBot-Mobile-" + $v + "-ios-unsigned.ipa") }
                + (if has("minOSVersion") then { minOSVersion: .minOSVersion } else {} end)
              else error("entry.json: non-numeric size for \($v)") end
          else error("entry.json: malformed date \"\($d)\" for \($v)") end
      elif ($v | test("^[0-9]+\\.[0-9]+\\.[0-9]+-")) then empty
      else error("entry.json: malformed version: \($v)") end
  ' "$f" >> "$tmp/entries.ndjson" || exit 1
done < "$tmp/list"

count=$(wc -l < "$tmp/entries.ndjson" | tr -d ' ')
[ "$count" -ge 1 ] || { echo "❌ no stable entries under $entries" >&2; exit 1; }

# Duplicates are a contradiction, not a merge case. Numeric (not string)
# semver sort: 0.30.0 > 0.10.0 > 0.9.0.
jq -s --arg base "$base" '
  if (group_by(.version) | map(length) | max) > 1 then
    error("duplicate versions in the entry set")
  else . end
  | sort_by(.version | split(".") | map(tonumber)) | reverse
  | { name: "PeakBot",
      identifier: "sh.shifu.peakbot.source",
      sourceURL: ($base + "/source.json"),
      apps: [ { name: "PeakBot",
                bundleIdentifier: "sh.shifu.mobile",
                developerName: "Patchnotes",
                localizedDescription: "Your AI agent, on your phone.",
                iconURL: ($base + "/icon.png"),
                versions: . } ] }
' < "$tmp/entries.ndjson"