#!/usr/bin/env bash
# Each example's one-line description lives in its example.yaml and is repeated in the table in
# examples/README.md. Fails when one is missing or the two differ.
set -euo pipefail
cd "$(dirname "$0")"
status=0
for yaml in */example.yaml; do
  name=${yaml%/example.yaml}
  desc=$(sed -n 's/^description: //p' "$yaml")
  if [ -z "$desc" ]; then
    echo "$yaml: add a one-line 'description:'" >&2
    status=1
    continue
  fi
  row="| [$name](./$name) | $desc |"
  if ! grep -qxF -- "$row" README.md; then
    echo "examples/README.md: the row for $name must be exactly: $row" >&2
    status=1
  fi
done
exit $status
