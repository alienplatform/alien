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
# only a verified finding fails; the rest are warnings. A missing file is not an executable.
#
# TruffleHog looks inside archives but reports the archive's own path, so a match in an
# executable packed in a .tgz (an npm package of a native binary) shows up as a match in the
# .tgz. When TRUFFLEHOG_BIN is set, an archive (gzip, tar or zip, by magic bytes) with only
# unconfirmed findings is extracted to a temporary directory and scanned again, and its contents
# are classified by the same rules, nested archives included. A verified finding in an archive
# fails as is. An archive that cannot be extracted safely (a member path that is absolute or
# contains "..", more than ARCHIVE_MAX_BYTES unpacked, nesting deeper than 3) or rescanned fails,
# as does an archive finding when TRUFFLEHOG_BIN is not set. Every other file fails on any
# finding. Values are never printed.
set -euo pipefail
findings="$1" report="$2" warnings="$3"
depth="${CLASSIFY_DEPTH:-0}"
max_bytes="${ARCHIVE_MAX_BYTES:-2147483648}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
tsv="$work/findings.tsv"

if ! jq -r 'select(.DetectorName != null) | [(if .Verified then "verified" elif ((.VerificationError // "") != "") then "unknown" else "unverified" end), .DetectorName, (.SourceMetadata.Data.Filesystem.file // "?"), (.SourceMetadata.Data.Filesystem.line // 0 | tostring)] | @tsv' "$findings" > "$tsv"; then
  exit 2
fi

magic() { od -An -tx1 -N4 "$1" | tr -d ' \n'; }

is_executable() {
  [ -f "$1" ] || return 1
  case "$(magic "$1")" in
    7f454c46) return 0 ;;                                     # ELF
    feedface|feedfacf|cefaedfe|cffaedfe|cafebabe) return 0 ;; # Mach-O (thin or universal)
    4d5a*) return 0 ;;                                        # PE (MZ)
  esac
  return 1
}

archive_kind() {
  [ -f "$1" ] || return 1
  case "$(magic "$1")" in
    1f8b*) echo gzip; return 0 ;;
    504b0304) echo zip; return 0 ;;
  esac
  # POSIX tar: "ustar" at offset 257.
  [ "$(od -An -c -j257 -N5 "$1" 2>/dev/null | tr -d ' \n')" = ustar ] && { echo tar; return 0; }
  return 1
}

# Lists member names, one per line. Fails when the archive cannot be read.
list_members() { # kind file
  case "$1" in
    gzip|tar) tar -tf "$2" 2>/dev/null ;;
    zip) command -v unzip >/dev/null && unzip -Z1 "$2" 2>/dev/null ;;
  esac
}

unpacked_size_ok() { # kind file
  local size
  case "$1" in
    gzip) size="$(gzip -dc < "$2" | head -c "$((max_bytes + 1))" | wc -c | tr -d ' ')" ;;
    tar) size="$(wc -c < "$2" | tr -d ' ')" ;;
    zip) size="$(unzip -Zt "$2" | awk '{for (i = 1; i <= NF; i++) if ($i == "bytes") { print $(i - 1); exit }}')" ;;
  esac
  [ -n "$size" ] && [ "$size" -le "$max_bytes" ]
}

# Extracts an archive into a new directory and prints that directory. Fails closed.
extract() { # file
  local file="$1" kind out members
  kind="$(archive_kind "$file")" || return 1
  members="$work/members.$$.$RANDOM"
  list_members "$kind" "$file" > "$members" || return 1
  # No absolute paths, no drive letters, no ".." component.
  if grep -qE '^/|^[A-Za-z]:|(^|/)\.\.(/|$)|\\' "$members"; then return 1; fi
  unpacked_size_ok "$kind" "$file" || return 1
  out="$(mktemp -d "$work/x.XXXXXX")"
  # Relative archive path: GNU tar on Windows reads "D:\..." as a remote host (host:file).
  case "$kind" in
    gzip) (cd "$(dirname "$file")" && tar -xzf "$(basename "$file")" -C "$out") || return 1 ;;
    tar) (cd "$(dirname "$file")" && tar -xf "$(basename "$file")" -C "$out") || return 1 ;;
    zip) unzip -qq "$file" -d "$out" || return 1 ;;
  esac
  echo "$out"
}

# Rescans an extracted archive and classifies its contents into this run's report and warnings.
# Returns 0 when nothing inside fails, 1 when something does or the archive cannot be checked.
rescan_archive() { # file
  local file="$1" out sub rc crc
  [ -n "${TRUFFLEHOG_BIN:-}" ] || return 1
  [ "$depth" -lt 3 ] || return 1
  out="$(extract "$file")" || return 1
  sub="$(mktemp -d "$work/s.XXXXXX")"
  rc=0
  "$TRUFFLEHOG_BIN" filesystem "$out" \
    --results=verified,unknown,unverified --json --fail --no-update --no-color \
    > "$sub/findings.json" 2> "$sub/stderr.txt" || rc=$?
  # --fail exits 183 when it found something. Anything else fails: 0 (contents show nothing on
  # their own, so the rescan does not account for the original findings) or an error.
  [ "$rc" -eq 183 ] || return 1
  crc=0
  CLASSIFY_DEPTH=$((depth + 1)) bash "$0" "$sub/findings.json" "$sub/report" "$sub/warnings" || crc=$?
  [ "$crc" -eq 2 ] && return 1
  # Name findings inside the archive by archive path plus member path. A literal string
  # replacement: paths come from archive contents and must never become program text.
  OUT_PREFIX="$out/" ARCHIVE_NAME="$file!" awk '
    { i = index($0, ENVIRON["OUT_PREFIX"])
      if (i) $0 = substr($0, 1, i - 1) ENVIRON["ARCHIVE_NAME"] substr($0, i + length(ENVIRON["OUT_PREFIX"]))
      print }' "$sub/warnings" >> "$warnings"
  OUT_PREFIX="$out/" ARCHIVE_NAME="$file!" awk '
    { i = index($0, ENVIRON["OUT_PREFIX"])
      if (i) $0 = substr($0, 1, i - 1) ENVIRON["ARCHIVE_NAME"] substr($0, i + length(ENVIRON["OUT_PREFIX"]))
      print }' "$sub/report" >> "$report"
  [ "$crc" -eq 0 ]
}

: > "$report"
: > "$warnings"
archives="$work/archives"
: > "$archives"
while IFS=$'\t' read -r status detector file line; do
  entry="$detector $file:$line status=$status"
  if [ "$status" != verified ] && is_executable "$file"; then
    echo "$entry (executable)" >> "$warnings"
  elif [ "$status" != verified ] && archive_kind "$file" >/dev/null; then
    printf '%s\t%s\n' "$file" "$entry" >> "$archives"
  else
    echo "$entry" >> "$report"
  fi
done < "$tsv"

# Each archive with only unconfirmed findings is checked once by looking inside it. When the
# check fails, its original findings fail.
cut -f1 "$archives" | sort -u | while IFS= read -r file; do
  [ -n "$file" ] || continue
  if ! rescan_archive "$file"; then
    awk -F'\t' -v f="$file" '$1 == f { print $2 }' "$archives" >> "$report"
  fi
done

[ -s "$report" ] && exit 1
exit 0
