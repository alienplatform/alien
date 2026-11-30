#!/usr/bin/env python3
"""An air-gapped site installed by an older alien-deploy keeps working after
the manager signs bundles with a key chain.

The environment of `airgapped.py` (a real manager, a kind cluster as the site,
the proxy in front of the manager), in unprotected mode, with two alien-deploy
builds:

1. The older build (`--old-alien-deploy`, e.g. a published release) does the
   first install on both sides: it asks the manager for a signature the way it
   always has, and the site verifies the bundle with the Ed25519 key it is
   given. The site pins that key.
2. The current build then runs on both machines, with the settings the older
   one left. It asks for the key chain; the site verifies the chain against the
   pinned key and pins the chain, with no admin input.
3. A second trip with the current build installs with the chain pin.
4. A bundle with only the Ed25519 signature (downloaded by the older build) is
   refused at the chain-pinned site, and the running release stays. The next
   trip with the current build installs it.

    python3 scripts/signed-release-e2e/compat.py --old-alien-deploy PATH --evidence DIR

Every request the older build sent to `/bundle-signature` and the answer are
kept in the evidence (`bundle-signature/`). Needs what `airgapped.py` needs.

With `--old-operator PATH` it checks the release-signing order instead, in
`run.py`'s protected environment: the current manager and CLI, and the older
Operator build. After a signed release-1 runs, the developer adds a CI key of
the composite type (`ecdsa-p256+mldsa65`) with `alien devices add-ci`; the
older Operator can't read the new signer list, so release-2 must not roll out
and release-1 keeps running. The Operator's refusal is kept in the evidence.
"""

import argparse
import hashlib
import json
import subprocess
import sys
import time
from pathlib import Path

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
import airgapped  # noqa: E402
import run as connected  # noqa: E402
from airgapped import CONTEXT, SITE  # noqa: E402
from run import log, run, wait_until  # noqa: E402

COMPOSITE = "ecdsa-p256+mldsa65"

# Printed by alien-deploy sync (crates/alien-deploy-cli/src/commands/sync.rs)
# when a site pinned to the Ed25519 key moves to the key chain.
CHAIN_MESSAGE = "The update carries the vendor's bundle key chain, signed by the key this site trusts."


def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


class CompatSuite(airgapped.AirgapSuite):
    def __init__(self, args):
        super().__init__(args)
        self.old_deploy = Path(args.old_alien_deploy or "/nonexistent").resolve()
        self.new_deploy = self.alien_deploy

    def helm_values(self):
        releases = json.loads(run(["helm", "list", "-n", SITE, "--kube-context", CONTEXT, "-o", "json"]).stdout)
        assert len(releases) == 1, releases
        return json.loads(run(["helm", "get", "values", releases[0]["name"], "-n", SITE,
                               "--kube-context", CONTEXT, "-o", "json"]).stdout)

    def keep_signature_exchange(self, name):
        capture = self.attack_dir / "capture"
        request = json.loads((capture / "bundle-signature-request.json").read_text())
        response = json.loads((capture / "bundle-signature-response.json").read_text())
        self.save(f"bundle-signature/{name}-request.json", request)
        self.save(f"bundle-signature/{name}-response.json", response)
        (capture / "bundle-signature-request.json").unlink()
        return request, response

    def check(self, name, summary, passed, **detail):
        result = {"attack": name, "summary": summary, "passed": bool(passed), **detail}
        self.save(f"compat/{name}.json", result)
        self.results.append(result)
        log(f"{name}: {'PASS' if passed else 'FAIL'} {detail}")
        return passed

    def site_outputs(self):
        return "\n".join(t["output"] for t in self.trip_log if t["machine"] == "site")

    def suite(self):
        self.save("binaries.json", {
            "old-alien-deploy": {"path": str(self.old_deploy), "sha256": sha256(self.old_deploy),
                                 "version": run([self.old_deploy, "--version"]).stdout.strip()},
            "new-alien-deploy": {"path": str(self.new_deploy), "sha256": sha256(self.new_deploy)},
            "alien-manager": {"path": str(self.binaries / "alien-manager"),
                              "sha256": sha256(self.binaries / "alien-manager")},
            "alien-operator": {"path": str(self.binaries / "alien-operator"),
                               "sha256": sha256(self.binaries / "alien-operator")},
            "commit": run(["git", "rev-parse", "HEAD"], cwd=airgapped.REPO).stdout.strip(),
        })

        # 1. The older build installs the site.
        self.alien_deploy = self.old_deploy
        self.trip_log = []
        self.release("release-1", signed=True)
        self.first_install()
        self.wait_for_message_only("release-1")
        self.save("compat/old-install.json", self.trip_log)
        request, response = self.keep_signature_exchange("old")
        values = self.helm_values().get("airgapped", {})
        self.check("old-client-signature", "the older build's signature request gets the answer it expects",
                   "format" not in request and "manifest" not in response and "keyChain" not in response
                   and response.get("publicKey") == self.onboard["bundleSigningKey"],
                   request_fields=sorted(request), response_fields=sorted(response))
        self.check("old-site-installs", "the older build verifies and installs the manager's bundle",
                   values.get("bundleSigningKey") == self.onboard["bundleSigningKey"]
                   and "bundleKeys" not in values, pinned=values)

        # 2. The current build moves the pin to the chain.
        self.alien_deploy = self.new_deploy
        self.trip_log = []
        self.released("release-2")
        self.trip()
        self.wait_for_message_only("release-2")
        self.save("compat/move-to-chain.json", self.trip_log)
        request, response = self.keep_signature_exchange("new")
        values = self.helm_values().get("airgapped", {})
        self.chain = values.get("bundleKeys")
        self.check("new-site-moves-to-chain", "the current build pins the chain with no admin input",
                   request.get("format") == 2 and response.get("keyChain") and self.chain
                   and values.get("bundleSigningKey") == self.onboard["bundleSigningKey"]
                   and CHAIN_MESSAGE in self.site_outputs(),
                   pinned=values)

        # 3. A second trip installs with the chain pin.
        self.trip_log = []
        self.released("release-3")
        self.trip()
        self.wait_for_message_only("release-3")
        self.save("compat/chain-install.json", self.trip_log)
        values = self.helm_values().get("airgapped", {})
        self.check("chain-install", "a second trip installs with the chain pin",
                   values.get("bundleKeys") == self.chain and CHAIN_MESSAGE not in self.site_outputs(),
                   pinned=values)

        # 4. A bundle without the chain is refused at the chain-pinned site.
        # The older build asks for the Ed25519 signature alone (format 1), so
        # its bundle is validly signed by the key the chain started from.
        # (Taking the chain out of a format-2 answer doesn't make one: that
        # signature covers the manifest with the chain in it, and the current
        # build refuses such a download online.)
        self.trip_log = []
        self.released("release-4")
        before = sorted(p.name for p in self.folder().glob("to-site/*.bundle"))
        self.load_attack({"name": "chain-stripped-answer", "http": [{"path": r"/bundle-signature$", "ops": [
            {"op": "delete", "path": ["manifest"]}, {"op": "delete", "path": ["keyChain"]}]}]})
        try:
            code, output = self.deploy_cli("online", "sync", "--folder", self.folder(), check=False)
        finally:
            self.clear_attack()
        self.keep_signature_exchange("chain-stripped")
        pending = sorted(p.name for p in self.folder().glob("to-site/*.bundle"))
        self.check("chain-stripped-answer-refused-online",
                   "the current build refuses a format-2 answer with the chain taken out",
                   code != 0 and "signature does not match" in output and pending == before,
                   online_exit=code, pending_before=before, pending=pending, output=output.strip().splitlines()[-2:])
        self.alien_deploy = self.old_deploy
        try:
            self.online()
        finally:
            self.alien_deploy = self.new_deploy
        request, _ = self.keep_signature_exchange("old-after-chain")
        assert "format" not in request, request
        code, output = self.site(check=False)
        time.sleep(10)
        self.save("compat/legacy-only-bundle.json", self.trip_log)
        self.check("legacy-only-refused", "a chain-pinned site refuses a bundle with only the Ed25519 signature",
                   code != 0 and self.app_message() == "release-3", site_exit=code,
                   output=output.strip().splitlines()[-3:])
        # The next trip with the current build replaces the refused bundle and
        # installs release-4 with the chain.
        self.trip_log = []
        self.trip()
        self.wait_for_message_only("release-4")
        self.save("compat/recovers.json", self.trip_log)
        self.check("recovers", "the next trip with the current build installs with the chain",
                   self.helm_values().get("airgapped", {}).get("bundleKeys") == self.chain)

        self.save("results.json", self.results)
        failed = [r["attack"] for r in self.results if not r["passed"]]
        log("ALL PASSED" if not failed else f"FAILED: {failed}")
        return not failed


class OperatorCompatSuite(connected.Suite):
    """The current manager and CLI with an older Operator build, in protected mode."""

    def __init__(self, args):
        super().__init__(args)
        self.old_operator = Path(args.old_operator).resolve()
        # run.py builds images from one directory: the current manager and CLI,
        # the older Operator.
        if not args.down:
            new = self.binaries
            self.binaries = self.work / "binaries"
            self.binaries.mkdir()
            for name in ("alien-manager", "alien"):
                (self.binaries / name).symlink_to(new / name)
            (self.binaries / "alien-operator").symlink_to(self.old_operator)

    def suite(self):
        self.save("binaries.json", {
            "old-alien-operator": {"path": str(self.old_operator), "sha256": sha256(self.old_operator)},
            "alien-manager": {"sha256": sha256(self.binaries / "alien-manager")},
            "alien": {"sha256": sha256(self.alien)},
            "commit": run(["git", "rev-parse", "HEAD"], cwd=connected.REPO).stdout.strip(),
        })
        self.release("release-1")
        self.install()
        self.wait_for_message("release-1")
        self.results.append({"attack": "old-operator-runs-release-1", "passed": True,
                             "summary": "the older Operator runs a signed release of the current CLI"})

        log(f"the developer adds a {COMPOSITE} CI key")
        status, output = self.terminal(["devices", "add-ci", "acme/other", "--algorithm", COMPOSITE])
        self.save("signing/add-ci-composite.txt", output)
        assert status == 0, output
        devices = self.alien_cli("devices", "list").stdout
        self.save("signing/devices-after.txt", devices)
        lists = self.manager_get(f"/v1/projects/{connected.PROJECT}/signer-lists")["items"]
        newest = max((json.loads(__import__("base64").b64decode(item["payload"])) for item in lists),
                     key=lambda statement: statement["sequence"])
        self.save("signing/newest-signer-list.json", newest)
        composite = [s for s in newest["body"]["signers"] if s["key"].startswith(COMPOSITE + ":")]
        assert composite, newest

        since = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        before = self.snapshot()
        # Signed by the P-256 CI key, under the new list.
        self.release_without_wait("release-2")
        time.sleep(120)
        message = self.app_message()
        logs = self.operator_logs(since)
        self.save("operator-after-list.log", logs)
        after = self.snapshot()
        deployment = self.deployments(self.install_name)
        self.save("deployment-after.json", deployment)
        refusal = [line for line in logs.splitlines()
                   if "signer" in line.lower() and any(w in line.lower() for w in ("refus", "invalid", "unknown", "fail"))]
        passed = message == "release-1" and bool(refusal)
        result = {"attack": "old-operator-composite-list",
                  "summary": "the older Operator keeps its plan when the signer list has a composite key",
                  "running": message, "refusal": refusal[:5], "passed": passed,
                  "changed": sorted(k for k in set(before) | set(after) if before.get(k) != after.get(k))}
        self.save("compat/old-operator-composite-list.json", result)
        self.results.append(result)
        log(f"old-operator-composite-list: {'PASS' if passed else 'FAIL'} (running {message}, refusal {refusal[:1]})")
        self.save("results.json", self.results)
        return all(r["passed"] for r in self.results)

    def release_without_wait(self, message):
        """`release`, which first waits for the deployment to run the last
        release; here the Operator is expected to stop taking new ones."""
        waiting, self.releases = self.releases, []
        try:
            return self.release(message)
        finally:
            self.releases = waiting + self.releases


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--old-alien-deploy", help="the older alien-deploy build")
    parser.add_argument("--old-operator", help="the older alien-operator build (checks the Operator instead)")
    parser.add_argument("--evidence", required=True, help="evidence directory")
    parser.add_argument("--alien", help="alien CLI binary (default: built by run.py)")
    parser.add_argument("--alien-deploy", help="current alien-deploy (default: <binaries>/alien-deploy)")
    parser.add_argument("--binaries", help="directory with the debug binaries (default: target/debug)")
    parser.add_argument("--down", action="store_true", help="remove everything the suite created")
    args = parser.parse_args()
    if args.old_operator:
        args.mode = "protected"
        suite = OperatorCompatSuite(args)
    else:
        if not args.old_alien_deploy and not args.down:
            parser.error("--old-alien-deploy or --old-operator is needed")
        args.mode = "unprotected"
        suite = CompatSuite(args)
    if args.down:
        suite.down()
        return 0
    log(f"evidence in {suite.evidence}")
    suite.up()
    return 0 if suite.suite() else 1


if __name__ == "__main__":
    sys.exit(main())
