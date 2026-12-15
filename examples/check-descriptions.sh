#!/usr/bin/env bash
# Each example's one-line description lives in its example.yaml and is repeated in the table in
# examples/README.md. Fails when one is missing or the two differ, or when a table row has no example.
set -euo pipefail
cd "$(dirname "$0")"
python3 - <<'PY'
import glob, os, re, sys, yaml

readme = open("README.md").read()
rows = dict(re.findall(r"^\| \[([^\]]+)\]\(\./\1\) \| (.*) \|$", readme, re.M))
errors = []
found = set()
for path in sorted(glob.glob("*/example.yaml")):
    name = os.path.dirname(path)
    found.add(name)
    desc = (yaml.safe_load(open(path)) or {}).get("description")
    if not isinstance(desc, str) or not desc.strip() or "\n" in desc.strip():
        errors.append(f"{path}: add a one-line 'description:'")
    elif rows.get(name) != desc:
        errors.append(f"examples/README.md: the row for {name} must be exactly: | [{name}](./{name}) | {desc} |")
for name in sorted(set(rows) - found):
    errors.append(f"examples/README.md lists {name}, which has no {name}/example.yaml")
for line in errors:
    print(line, file=sys.stderr)
sys.exit(1 if errors else 0)
PY
