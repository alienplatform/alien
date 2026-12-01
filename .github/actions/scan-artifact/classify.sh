#!/usr/bin/env bash
# Sorts TruffleHog JSON findings into failing findings and warnings.
# Usage: classify.sh <findings.json> <report-file> <warnings-file>
# Exit 0: nothing fails. Exit 1: at least one failing finding (listed in the report).
# Exit 2: the findings do not parse (fail closed).
#
# Status is verified, unknown (the vendor check errored) or unverified (the vendor rejected the
# candidate). Compiled executables are full of random byte runs next to short keywords ("box",
# "atera"), which keyword detectors report as candidates the vendor rejects or answers oddly
# (Atera returns 403, reported as unknown). In an executable (ELF, Mach-O or PE, by magic bytes)
# only a verified finding fails; the rest are warnings. Every other file, archives and data files
# included, fails on any finding. A missing file is not an executable. Values are never printed.
set -euo pipefail
findings="$1" report="$2" warnings="$3"
tsv="$(mktemp)"
trap 'rm -f "$tsv"' EXIT

if ! jq -r 'select(.DetectorName != null) | [(if .Verified then "verified" elif ((.VerificationError // "") != "") then "unknown" else "unverified" end), .DetectorName, (.SourceMetadata.Data.Filesystem.file // "?"), (.SourceMetadata.Data.Filesystem.line // 0 | tostring)] | @tsv' "$findings" > "$tsv"; then
  exit 2
fi

is_executable() {
  [ -f "$1" ] || return 1
  local magic
  magic="$(od -An -tx1 -N4 "$1" | tr -d ' \n')"
  case "$magic" in
    7f454c46) return 0 ;;                                     # ELF
    feedface|feedfacf|cefaedfe|cffaedfe|cafebabe) return 0 ;; # Mach-O (thin or universal)
    4d5a*) return 0 ;;                                        # PE (MZ)
  esac
  return 1
}

: > "$report"
: > "$warnings"
while IFS=$'\t' read -r status detector file line; do
  entry="$detector $file:$line status=$status"
  if [ "$status" != verified ] && is_executable "$file"; then
    echo "$entry (executable)" >> "$warnings"
  else
    echo "$entry" >> "$report"
  fi
done < "$tsv"

[ -s "$report" ] && exit 1
exit 0
