#!/usr/bin/env python3
"""Fail when an artifact upload or cache step could include env or key files.

Reads every workflow in .github/workflows/ and every composite action in
.github/actions/. An `actions/upload-artifact` or `actions/cache` step fails when
a `path` entry matches a sensitive file pattern, or when an upload sets
`include-hidden-files` to anything but false without an allow-list entry. Every
`actions/upload-artifact` step must also be directly preceded by a
`./.github/actions/scan-artifact` step in the same job with the same `path` and `if`,
which runs a secret scan on exactly those paths. The scan step may not set
`continue-on-error`. An upload that uses `always()`, `failure()` or `cancelled()` in its
`if` must be exactly `(<scan if>) && steps.<scan id>.outcome == 'success'` (the scan condition
in parentheses, so an `||` in it cannot bypass the gate), so a failed scan always stops the upload.

Needs PyYAML (`python3 -m venv .venv && .venv/bin/pip install pyyaml==6.0.2`, then use
`.venv/bin/python`).

Allow list: .github/artifact-allowlist.txt, one `workflow:step-name | reason`
per line. Keep this file identical in every repo that carries it.

Usage: python3 -I scripts/check-artifact-paths.py [--root DIR] [--allowlist FILE]
"""

import argparse
import fnmatch
import re
import sys
from pathlib import Path

try:
    import yaml
except ImportError:
    sys.exit("PyYAML is required: python3 -m venv .venv && .venv/bin/pip install pyyaml==6.0.2, then run this script with .venv/bin/python")

# Matched case-insensitively against every component of a path entry.
PATH_PATTERNS = [
    ".env",
    ".env.*",
    "*.env",
    "*kubeconfig*",
    ".kube",
    "*.pem",
    "*.p12",
    "*key*.json",
    "*credentials*",
    "*.tfstate*",
    "id_rsa*",
]


# Whole-checkout or home-directory paths include every file below them.
BROAD_PATHS = {"", "*", "**", "~", "$home", "${{ github.workspace }}", "$github_workspace"}


def is_broad(entry):
    text = entry.replace("\\", "/").lower()
    while text.startswith("./"):
        text = text[2:]
    text = text.rstrip("/")
    if text == ".":
        text = ""
    return text in BROAD_PATHS or text.removesuffix("/**").removesuffix("/*") in BROAD_PATHS


def path_findings(value):
    found = []
    for raw in str(value).splitlines():
        entry = raw.strip()
        if not entry or entry.startswith("!"):
            continue
        if is_broad(entry):
            found.append(f"path `{entry}` includes the whole checkout or home directory")
            continue
        for part in entry.replace("\\", "/").split("/"):
            for pattern in PATH_PATTERNS:
                if fnmatch.fnmatchcase(part.lower(), pattern):
                    found.append(f"path `{entry}` matches `{pattern}`")
                    break
            else:
                continue
            break
    return found


def load_allowlist(path):
    allowed = set()
    if not path.is_file():
        return allowed
    for number, line in enumerate(path.read_text().splitlines(), 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        key, sep, reason = line.partition("|")
        if not sep or not reason.strip() or ":" not in key:
            raise SystemExit(f"{path}:{number}: expected `workflow:step-name | reason`")
        allowed.add(key.strip())
    return allowed


def step_lists(document):
    """One list of steps per job (or per composite action): a scan only covers its own job."""
    if not isinstance(document, dict):
        return
    for job in (document.get("jobs") or {}).values():
        if isinstance(job, dict):
            yield job.get("steps") or []
    runs = document.get("runs")
    if isinstance(runs, dict):
        yield runs.get("steps") or []


# The action may live under a checkout `path:` (for example `./.ci-tool-versions/.github/...`), but
# must be a plain relative directory of the workspace: no `..`, no absolute path, no `@ref`.
SCAN_ACTION = "./.github/actions/scan-artifact"
SCAN_ACTION_RE = re.compile(r"^\./(?:(?!\.\.?/)[A-Za-z0-9_.-]+/)*\.github/actions/scan-artifact$")
# A status function makes a step run after an earlier step failed.
ALWAYS_RUN_RE = re.compile(r"\b(always|failure|cancelled)\s*\(", re.IGNORECASE)


def bare_condition(value):
    """An `if` value without the optional `${{ }}` wrapper and extra whitespace."""
    text = " ".join(str(value if value is not None else "").split())
    if text.startswith("${{") and text.endswith("}}"):
        text = text[3:-2].strip()
    return text


def scan_problem(previous, step):
    """Why the step before an upload is not a valid secret scan of it, or None."""
    if not isinstance(previous, dict) or not SCAN_ACTION_RE.match(str(previous.get("uses") or "").strip()):
        return f"has no `{SCAN_ACTION}` step directly before it"
    scan_path = str((previous.get("with") or {}).get("path", "")).strip()
    if scan_path != str((step.get("with") or {}).get("path", "")).strip():
        return "is preceded by a scan step with a different `path`"
    scan_if = bare_condition(previous.get("if"))
    upload_if = bare_condition(step.get("if"))
    if ALWAYS_RUN_RE.search(upload_if):
        # The upload runs after failures (to keep evidence), so it must also require the scan to
        # have succeeded: `(<scan if>) && steps.<scan id>.outcome == 'success'`. The parentheses are
        # required: `a || b && gate` would still run on `a` after a failed scan.
        scan_id = str(previous.get("id") or "")
        gate = f"steps.{scan_id}.outcome == 'success'"
        if not scan_id or upload_if != f"({scan_if}) && {gate}":
            return (
                "uses `always()`, `failure()` or `cancelled()` in `if` without "
                "`(<scan if>) && steps.<scan id>.outcome == 'success'`, so it could run after a failed scan"
            )
    elif scan_if != upload_if:
        return "is preceded by a scan step with a different `if`"
    if previous.get("continue-on-error") not in (None, False, "false"):
        return "is preceded by a scan step that sets `continue-on-error`"
    return None


def check_steps(steps, label, allowed):
    problems = []
    previous = None
    for index, step in enumerate(steps, 1):
        before, previous = previous, step
        if not isinstance(step, dict):
            continue
        uses = str(step.get("uses") or "")
        is_upload = uses.startswith("actions/upload-artifact")
        if not (is_upload or uses.startswith("actions/cache")):
            continue
        name = str(step.get("name") or f"step-{index}")
        key = f"{label}:{name}"
        with_ = step.get("with") or {}
        found = path_findings(with_.get("path", ""))
        hidden = str(with_.get("include-hidden-files", "false")).strip().lower()
        if is_upload and hidden != "false":
            found.append("sets `include-hidden-files`")
        if is_upload:
            reason = scan_problem(before, step)
            if reason:
                problems.append(f"{key}: {reason}")
        if found and key not in allowed:
            problems.extend(f"{key}: {item}" for item in found)
    return problems


def check_file(path, label, allowed):
    problems = []
    document = yaml.safe_load(path.read_text())
    for steps in step_lists(document):
        problems += check_steps(steps, label, allowed)
    return problems


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", default=str(Path(__file__).resolve().parent.parent))
    parser.add_argument("--allowlist")
    args = parser.parse_args()
    root = Path(args.root)
    allowed = load_allowlist(Path(args.allowlist) if args.allowlist else root / ".github/artifact-allowlist.txt")

    files = sorted((root / ".github/workflows").glob("*.y*ml"))
    files += sorted((root / ".github/actions").glob("*/action.y*ml"))
    problems = []
    for path in files:
        label = path.name if path.parent.name == "workflows" else f"actions/{path.parent.name}/{path.name}"
        problems += check_file(path, label, allowed)

    if problems:
        print("Artifact or cache steps that could include env or key files:")
        for problem in problems:
            print(f"  {problem}")
        print("Upload only the files that are needed. If a step is reviewed and safe, add")
        print("`workflow:step-name | reason` to .github/artifact-allowlist.txt.")
        return 1
    print(f"checked {len(files)} workflow and action files: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
