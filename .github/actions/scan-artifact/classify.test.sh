#!/usr/bin/env bash
# Tests classify.sh on saved TruffleHog JSON findings:
# each status (verified, unknown, unverified) in a text file, an ELF executable and an archive,
# and archives looked inside with a stand-in for TruffleHog.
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

# Archives. A stand-in for TruffleHog reports an unverified Box finding for every file under the
# scanned directory that contains "box" (also inside gzip), which is how the real scan sees a packed binary.
cat > "$tmp/fake-trufflehog" <<'STUB'
#!/usr/bin/env bash
dir="$2" found=0
while IFS= read -r f; do
  # Like the real scan, it looks inside gzip files too.
  if grep -qa box "$f" || { gzip -t "$f" 2>/dev/null && gzip -dc "$f" | grep -qa box; }; then
    printf '{"DetectorName":"Box","Verified":false,"Raw":"rawvalue-sentinel","SourceMetadata":{"Data":{"Filesystem":{"file":"%s","line":1}}}}\n' "$f"
    found=1
  fi
done < <(find "$dir" -type f)
[ "$found" -eq 1 ] && exit 183
exit 0
STUB
chmod +x "$tmp/fake-trufflehog"

mkarchive() { # name, then files to pack from $tmp/pack (relative)
  local name="$1"; shift
  (cd "$tmp/pack" && tar -czf "$tmp/$name" "$@")
}
mkdir -p "$tmp/pack"
cp "$tmp/app" "$tmp/pack/app"
cp "$tmp/config.env" "$tmp/pack/config.env"
printf 'nothing to see\n' > "$tmp/pack/plain.txt"
mkarchive bin.tgz app
mkarchive text.tgz config.env
mkarchive clean.tgz plain.txt
cp "$tmp/bin.tgz" "$tmp/pack/inner.tgz"
mkarchive nested.tgz inner.tgz
mkdir -p "$tmp/pack/sub"
printf 'box 0123456789abcdef0123456789abcdef\n' > "$tmp/pack/escape.txt"
(cd "$tmp/pack/sub" && tar -czPf "$tmp/escape.tgz" ../escape.txt)

export TRUFFLEHOG_BIN="$tmp/fake-trufflehog"
check "unverified in an archive of an executable warns" 0 "$(finding unverified "$tmp/bin.tgz")"
grep -q "bin.tgz!app" "$tmp/warnings" || { echo "FAIL archive warning names the member"; failures=$((failures + 1)); }
check "unknown in an archive of an executable warns" 0 "$(finding unknown "$tmp/bin.tgz")"
check "unverified in an archive of a text file fails" 1 "$(finding unverified "$tmp/text.tgz")"
check "verified in an archive fails without a rescan" 1 "$(finding verified "$tmp/bin.tgz")"
check "archive whose contents show nothing fails" 1 "$(finding unverified "$tmp/clean.tgz")"
check "nested archive of an executable warns" 0 "$(finding unverified "$tmp/nested.tgz")"
# A nested archive whose name is shell or sed syntax is only ever data.
# A command it could run would create scan-pwned in the working directory.
rm -f scan-pwned
cp "$tmp/bin.tgz" "$tmp/pack/x|;e touch scan-pwned;#.tgz"
(cd "$tmp/pack" && tar -czf "$tmp/tricky.tgz" "x|;e touch scan-pwned;#.tgz")
check "nested archive with a hostile name warns" 0 "$(finding unverified "$tmp/tricky.tgz")"
[ ! -e scan-pwned ] || { rm -f scan-pwned; echo "FAIL an archive name ran a command"; failures=$((failures + 1)); }
(cd "$tmp/pack" && tar -cf "$tmp/bin.tar" app && tar -cf "$tmp/text.tar" config.env)
check "unverified in a tar of an executable warns" 0 "$(finding unverified "$tmp/bin.tar")"
check "unverified in a tar of a text file fails" 1 "$(finding unverified "$tmp/text.tar")"
if command -v zip >/dev/null && command -v unzip >/dev/null; then
  (cd "$tmp/pack" && zip -q "$tmp/bin.zip" app && zip -q "$tmp/text.zip" config.env)
  check "unverified in a zip of an executable warns" 0 "$(finding unverified "$tmp/bin.zip")"
  check "unverified in a zip of a text file fails" 1 "$(finding unverified "$tmp/text.zip")"
else
  echo "skip zip cases: zip or unzip not installed"
fi
check "archive with a .. member fails" 1 "$(finding unverified "$tmp/escape.tgz")"
check "unextractable archive fails" 1 "$(finding unverified "$tmp/bundle.zip")"
ARCHIVE_MAX_BYTES=10 check "archive over the size cap fails" 1 "$(finding unverified "$tmp/bin.tgz")"
unset TRUFFLEHOG_BIN
check "archive fails when no rescan is possible" 1 "$(finding unverified "$tmp/bin.tgz")"

[ "$failures" -eq 0 ] || { echo "$failures failed"; exit 1; }
echo "all passed"
