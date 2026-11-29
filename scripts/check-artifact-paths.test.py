#!/usr/bin/env python3
"""Run the artifact path check against fixture workflows."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parent / "check-artifact-paths.py"

# The step that uploaded the env file in the old end-to-end workflow.
OLD_E2E_UPLOAD = """
jobs:
  e2e:
    steps:
      - name: Upload .env.test artifact
        uses: actions/upload-artifact@v7
        with:
          name: env-test-e2e
          path: |
            .env.test
            .alien-kubeconfigs/
          if-no-files-found: error
          include-hidden-files: true
          retention-days: 1
"""


def step(uses, path, extra="", scan=True):
    scan_step = ""
    if scan and uses.startswith("actions/upload-artifact"):
        scan_step = f"""      - uses: ./.github/actions/scan-artifact
        with:
          path: {path}
"""
    return f"""
jobs:
  j:
    steps:
{scan_step}      - name: S
        uses: {uses}
        with:
          path: {path}
{extra}"""


class ArtifactPathsTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def run_check(self):
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--root", str(self.root)],
            capture_output=True, text=True,
        )

    def test_old_env_upload_fails(self):
        self.write(".github/workflows/e2e.yml", OLD_E2E_UPLOAD)
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("e2e.yml:Upload .env.test artifact", result.stdout)
        self.assertIn("`.env.test` matches `.env.*`", result.stdout)
        self.assertIn("`.alien-kubeconfigs/` matches `*kubeconfig*`", result.stdout)
        self.assertIn("include-hidden-files", result.stdout)

    def test_hidden_files_upload_fails(self):
        self.write(".github/workflows/a.yml", step("actions/upload-artifact@v4", "build/", "          include-hidden-files: true\n"))
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("include-hidden-files", result.stdout)

    def test_hidden_files_false_passes(self):
        self.write(".github/workflows/a.yml", step("actions/upload-artifact@v4", "build/", "          include-hidden-files: false\n"))
        self.assertEqual(self.run_check().returncode, 0)

    def test_upload_without_scan_fails(self):
        self.write(".github/workflows/a.yml", step("actions/upload-artifact@v4", "build/", scan=False))
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("a.yml:S: has no `./.github/actions/scan-artifact` step directly before it", result.stdout)

    def test_scan_of_other_path_or_condition_fails(self):
        other_path = step("actions/upload-artifact@v4", "build/").replace("path: build/", "path: dist/", 1)
        self.write(".github/workflows/a.yml", other_path)
        self.assertIn("different `path`", self.run_check().stdout)
        other_if = step("actions/upload-artifact@v4", "build/").replace(
            "      - name: S\n        uses", "      - name: S\n        if: matrix.os == 'linux'\n        uses")
        self.write(".github/workflows/a.yml", other_if)
        self.assertIn("different `if`", self.run_check().stdout)

    def test_scan_that_continues_on_error_fails(self):
        text = step("actions/upload-artifact@v4", "build/").replace(
            "      - uses: ./.github/actions/scan-artifact\n", "      - uses: ./.github/actions/scan-artifact\n        continue-on-error: true\n")
        self.write(".github/workflows/a.yml", text)
        self.assertIn("continue-on-error", self.run_check().stdout)

    def test_scan_not_directly_before_fails(self):
        text = step("actions/upload-artifact@v4", "build/").replace(
            "      - name: S\n", "      - run: echo hi\n      - name: S\n")
        self.write(".github/workflows/a.yml", text)
        self.assertIn("has no `./.github/actions/scan-artifact` step", self.run_check().stdout)

    def test_scan_in_another_job_fails(self):
        self.write(".github/workflows/a.yml", """
jobs:
  a:
    steps:
      - uses: ./.github/actions/scan-artifact
        with:
          path: build/
  b:
    steps:
      - uses: actions/upload-artifact@v7
        with:
          path: build/
""")
        result = self.run_check()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("no `./.github/actions/scan-artifact` step directly before", result.stdout)

    def test_upload_that_runs_after_a_failed_scan_fails(self):
        for condition in ("always()", "failure() || success()", "${{ !cancelled() }}"):
            self.write(".github/workflows/a.yml", step("actions/upload-artifact@v7", "build/", f"        if: {condition}\n").replace(
                "          path: build/\n      - name: S", f"          path: build/\n        if: {condition}\n      - name: S"))
            result = self.run_check()
            self.assertEqual(result.returncode, 1, condition)
            self.assertIn("after a failed scan", result.stdout)

    def test_always_upload_gated_on_scan_outcome(self):
        def workflow(upload_if, scan_id="scan"):
            return f"""
jobs:
  j:
    steps:
      - id: {scan_id}
        if: always()
        uses: ./.github/actions/scan-artifact
        with:
          path: build/
      - if: {upload_if}
        uses: actions/upload-artifact@v7
        with:
          path: build/
"""
        self.write(".github/workflows/a.yml", workflow("(always()) && steps.scan.outcome == 'success'"))
        self.assertEqual(self.run_check().returncode, 0)
        self.write(".github/workflows/a.yml", workflow("${{ (always()) && steps.scan.outcome == 'success' }}"))
        self.assertEqual(self.run_check().returncode, 0)
        for bad in ("always()", "always() && steps.scan.outcome == 'success'", "(always()) && steps.other.outcome == 'success'", "steps.scan.outcome == 'success' || always()"):
            self.write(".github/workflows/a.yml", workflow(bad))
            self.assertEqual(self.run_check().returncode, 1, bad)

    def test_or_condition_must_be_parenthesized(self):
        def workflow(scan_if, upload_if):
            return f"""
jobs:
  j:
    steps:
      - id: scan
        if: {scan_if}
        uses: ./.github/actions/scan-artifact
        with:
          path: build/
      - if: {upload_if}
        uses: actions/upload-artifact@v7
        with:
          path: build/
"""
        either = "failure() || cancelled()"
        self.write(".github/workflows/a.yml", workflow(either, f"{either} && steps.scan.outcome == 'success'"))
        self.assertEqual(self.run_check().returncode, 1)
        self.write(".github/workflows/a.yml", workflow(either, f"({either}) && steps.scan.outcome == 'success'"))
        self.assertEqual(self.run_check().returncode, 0)

    def test_plain_condition_passes(self):
        self.write(".github/workflows/a.yml", step("actions/upload-artifact@v7", "build/", "        if: matrix.os == 'linux'\n").replace(
            "          path: build/\n      - name: S", "          path: build/\n        if: matrix.os == 'linux'\n      - name: S"))
        self.assertEqual(self.run_check().returncode, 0)

    def test_scan_action_under_checkout_path(self):
        base = step("actions/upload-artifact@v4", "build/")
        for good in ("./.npm-dev-tools/.github/actions/scan-artifact", "./.ci-tool-versions/.github/actions/scan-artifact"):
            self.write(".github/workflows/a.yml", base.replace("./.github/actions/scan-artifact", good))
            self.assertEqual(self.run_check().returncode, 0, good)
        for bad in ("./../x/.github/actions/scan-artifact", "./tools/.github/actions/scan-artifact@v1", "/tmp/.github/actions/scan-artifact"):
            self.write(".github/workflows/a.yml", base.replace("./.github/actions/scan-artifact", bad))
            self.assertEqual(self.run_check().returncode, 1, bad)

    def test_good_upload_passes(self):
        self.write(".github/workflows/a.yml", step("actions/upload-artifact@v4", "target/release/tool"))
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_cache_and_composite_action_are_checked(self):
        self.write(".github/workflows/a.yml", step("actions/cache@v4", "~/.kube/"))
        self.write(
            ".github/actions/x/action.yml",
            "runs:\n  using: composite\n  steps:\n    - uses: actions/cache/save@v4\n      with:\n        path: certs/server.pem\n",
        )
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("a.yml:S", result.stdout)
        self.assertIn("actions/x/action.yml:step-1", result.stdout)

    def test_each_pattern(self):
        for bad in [".env", ".env.prod", "ci.env", "my-kubeconfig", "a/.kube/config", "k.pem", "k.p12",
                    "service-key.json", "aws-credentials", "terraform.tfstate.backup", "id_rsa.pub", "A/.ENV"]:
            with self.subTest(bad=bad):
                self.write(".github/workflows/a.yml", step("actions/upload-artifact@v4", f"'{bad}'"))
                self.assertEqual(self.run_check().returncode, 1)

    def test_broad_paths_fail(self):
        for bad in [".", "./", "'*'", "'**'", "~", "~/", "./**", "${{ github.workspace }}", "${{ github.workspace }}/**"]:
            with self.subTest(bad=bad):
                self.write(".github/workflows/a.yml", step("actions/cache@v4", f"\"{bad}\"" if "'" not in bad else bad))
                result = self.run_check()
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("whole checkout or home directory", result.stdout)

    def test_negated_and_plain_paths_pass(self):
        self.write(".github/workflows/a.yml", step("actions/cache@v4", "|\n            dist/\n            !dist/.env\n            node_modules"))
        self.assertEqual(self.run_check().returncode, 0)

    def test_allow_list(self):
        scan = "      - uses: ./.github/actions/scan-artifact\n        with:\n          path: |\n            .env.test\n            .alien-kubeconfigs/\n"
        self.write(".github/workflows/e2e.yml", OLD_E2E_UPLOAD.replace("      - name: Upload", scan + "      - name: Upload"))
        self.write(".github/artifact-allowlist.txt", "# c\ne2e.yml:Upload .env.test artifact | test fixture\n")
        self.assertEqual(self.run_check().returncode, 0)

    def test_allow_list_needs_reason(self):
        self.write(".github/workflows/a.yml", step("actions/upload-artifact@v4", "x"))
        self.write(".github/artifact-allowlist.txt", "a.yml:S\n")
        self.assertNotEqual(self.run_check().returncode, 0)


if __name__ == "__main__":
    unittest.main()
