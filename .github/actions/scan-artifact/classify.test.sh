#!/usr/bin/env bash
# Tests classify.sh on saved TruffleHog JSON findings:
# each status (verified, unknown, unverified) in a text file, an ELF executable and an archive.
set -euo pipefail
classify="$(cd "$(dirname "$0")" && pwd)/classify.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

printf 'TOKEN=box 0123456789abcdef0123456789abcdef\n' > "$tmp/config.env"
printf '\x7fELF\x02\x01\x01\x00\x00\x00box\x000123456789abcdef0123456789abcdef\x00' > "$tmp/app"
printf 'PK\x03\x04\x00\x00box\x000123456789abcdef0123456789abcdef\x00' > "$tmp/bundle.zip"

finding() { # status file
  local verified=false err=""
  [ "$1" = verified ] && verified=true
  [ "$1" = unknown ] && err='"VerificationError":"unexpected status code 403",'
  # Raw, RawV2 and Redacted carry the matched value in real output; the classifier must never print them.
  printf '{"DetectorName":"Box","Verified":%s,%s"Raw":"rawvalue-sentinel","RawV2":"rawv2value-sentinel","Redacted":"redacted-sentinel","SourceMetadata":{"Data":{"Filesystem":{"file":"%s","line":1}}}}\n' "$verified" "$err" "$2"
}

failures=0
check() { # name expected-exit json
  local got=0
  printf '%s' "$3" > "$tmp/findings.json"
  bash "$classify" "$tmp/findings.json" "$tmp/report" "$tmp/warnings" || got=$?
  if [ "$got" -eq "$2" ]; then echo "ok   $1"; else echo "FAIL $1: expected exit $2, got $got"; failures=$((failures + 1)); fi
  if cat "$tmp/report" "$tmp/warnings" 2>/dev/null | grep -qE '0123456789abcdef|sentinel'; then
    echo "FAIL $1: a value was printed"; failures=$((failures + 1))
  fi
}

for status in verified unknown unverified; do
  check "$status in a text file fails" 1 "$(finding "$status" "$tmp/config.env")"
  check "$status in an archive fails" 1 "$(finding "$status" "$tmp/bundle.zip")"
done
check "verified in an executable fails" 1 "$(finding verified "$tmp/app")"
check "unknown in an executable warns" 0 "$(finding unknown "$tmp/app")"
check "unverified in an executable warns" 0 "$(finding unverified "$tmp/app")"
check "missing file fails" 1 "$(finding unverified "$tmp/gone")"
check "no findings passes" 0 ""
check "unparseable output fails closed" 2 "not json"
check "executable warning plus text finding fails" 1 "$(finding unverified "$tmp/app")
$(finding unverified "$tmp/config.env")"

grep -q "status=unverified (executable)" "$tmp/warnings" || { echo "FAIL warning line format"; failures=$((failures + 1)); }

[ "$failures" -eq 0 ] || { echo "$failures failed"; exit 1; }
echo "all passed"
