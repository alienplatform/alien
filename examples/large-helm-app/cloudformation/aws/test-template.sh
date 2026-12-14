#!/usr/bin/env bash
# Validates examples/large-helm-app/cloudformation/aws/template.yaml without AWS credentials:
#   1. cfn-lint (zero errors, zero warnings)
#   2. Template structure, parameters, conditions, rules, outputs, and security invariants
#   3. Extracted inline Python Lambda custom resource handler unit tests against a local HTTP
#      server standing in for CloudFormation ResponseURL
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
TEMPLATE="${1:-$DIR/template.yaml}"

if [[ ! -f "$TEMPLATE" ]]; then
  echo "FAIL: template not found: $TEMPLATE" >&2
  exit 1
fi

echo "==> Running cfn-lint on $TEMPLATE"
if ! command -v cfn-lint >/dev/null 2>&1; then
  echo "FAIL: cfn-lint is required (install via 'uv tool install cfn-lint' or 'pip install cfn-lint')" >&2
  exit 1
fi
cfn_out="$(cfn-lint --non-zero-exit-code warning --regions us-east-1 us-east-2 eu-west-1 ap-southeast-1 -t "$TEMPLATE" 2>&1)" || {
  echo "$cfn_out" >&2
  echo "FAIL: cfn-lint reported errors or warnings" >&2
  exit 1
}
if [[ -n "$cfn_out" ]]; then
  echo "$cfn_out" >&2
  echo "FAIL: cfn-lint produced unexpected output" >&2
  exit 1
fi
echo "OK: cfn-lint passed with zero errors and zero warnings"

echo "==> Running template structural, security, and extracted Lambda unit tests"
python3 - "$TEMPLATE" <<'PY'
import http.server
import io
import json
import re
import subprocess
import sys
import threading
import types
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

import yaml

TEMPLATE_PATH = Path(sys.argv[1])
RAW_TEXT = TEMPLATE_PATH.read_text(encoding="utf-8")


class CfnLoader(yaml.SafeLoader):
    pass


def _cfn_tag(tag_name):
    def constructor(loader, node):
        if isinstance(node, yaml.ScalarNode):
            return {tag_name: loader.construct_scalar(node)}
        if isinstance(node, yaml.SequenceNode):
            return {tag_name: loader.construct_sequence(node)}
        if isinstance(node, yaml.MappingNode):
            return {tag_name: loader.construct_mapping(node)}
        raise TypeError(f"Unsupported YAML node for {tag_name}: {type(node)}")

    return constructor


for short, long_name in [
    ("!Ref", "Ref"),
    ("!Sub", "Fn::Sub"),
    ("!GetAtt", "Fn::GetAtt"),
    ("!If", "Fn::If"),
    ("!Equals", "Fn::Equals"),
    ("!Not", "Fn::Not"),
    ("!And", "Fn::And"),
    ("!Or", "Fn::Or"),
    ("!Select", "Fn::Select"),
    ("!GetAZs", "Fn::GetAZs"),
    ("!Join", "Fn::Join"),
    ("!Condition", "Condition"),
    ("!FindInMap", "Fn::FindInMap"),
    ("!Base64", "Fn::Base64"),
    ("!Cidr", "Fn::Cidr"),
    ("!Split", "Fn::Split"),
    ("!ImportValue", "Fn::ImportValue"),
]:
    CfnLoader.add_constructor(short, _cfn_tag(long_name))

DOC = yaml.load(RAW_TEXT, Loader=CfnLoader)


class _CfnCallbackServer:
    """Local HTTP server capturing PUT requests to CloudFormation ResponseURL."""

    def __init__(self):
        self.requests = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_PUT(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length).decode("utf-8")
                outer.requests.append(
                    {
                        "path": self.path,
                        "headers": dict(self.headers),
                        "body": json.loads(body),
                    }
                )
                self.send_response(200)
                self.end_headers()

            def log_message(self, fmt, *args):
                pass

        self._server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._server.server_port}/cfn-response"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def close(self):
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)


def load_inline_lambda_module(fake_boto3):
    zip_code = DOC["Resources"]["InstallerFunction"]["Properties"]["Code"]["ZipFile"]
    mod = types.ModuleType("cfn_installer_lambda")
    with mock.patch.dict(sys.modules, {"boto3": fake_boto3}):
        exec(compile(zip_code, "<template:InstallerFunction>", "exec"), mod.__dict__)
    return mod


class TemplateStructureAndSecurityTests(unittest.TestCase):
    def test_template_fits_direct_body_limit(self):
        size = len(RAW_TEXT.encode("utf-8"))
        self.assertLessEqual(
            size,
            51200,
            f"template.yaml is {size} bytes; keep <= 51200 bytes for direct --template-body deploys",
        )

    def test_parameters_and_interface(self):
        params = DOC["Parameters"]
        expected = {
            "Registry",
            "Chart",
            "Namespace",
            "SetupCode",
            "Name",
            "VpcId",
            "PrivateSubnetIds",
            "DeletionProtection",
            "FinalSnapshot",
            "IamRolePath",
            "IamPermissionsBoundary",
            "IamNamePrefix",
        }
        self.assertTrue(expected.issubset(params.keys()), f"Missing params: {expected - set(params)}")
        self.assertIs(params["SetupCode"].get("NoEcho"), True, "SetupCode must have NoEcho: true")
        self.assertEqual(params["Name"]["AllowedPattern"], "^[a-z][a-z0-9]{2,19}$")
        self.assertEqual(params["DeletionProtection"]["Default"], "true")
        self.assertEqual(params["FinalSnapshot"]["Default"], "true")
        self.assertEqual(params["IamRolePath"]["Default"], "/")
        self.assertEqual(params["IamPermissionsBoundary"]["Default"], "")
        self.assertEqual(params["IamNamePrefix"]["Default"], "")
        self.assertEqual(params["IamNamePrefix"]["AllowedPattern"], "^[A-Za-z0-9+=,.@_-]{0,9}$")

        iface = DOC["Metadata"]["AWS::CloudFormation::Interface"]
        grouped = {p for g in iface["ParameterGroups"] for p in g["Parameters"]}
        self.assertEqual(grouped, set(params.keys()), "ParameterGroups must cover every parameter")
        self.assertTrue(set(params.keys()).issubset(iface["ParameterLabels"].keys()))

    def test_conditions_and_vpc_rules(self):
        conditions = DOC["Conditions"]
        for name in ("CreateVpc", "UseExistingVpc", "HasPermissionsBoundary", "TakeFinalSnapshot", "SkipFinalSnapshot"):
            self.assertIn(name, conditions)
        rules = DOC.get("Rules", {})
        self.assertGreaterEqual(len(rules), 2, "Must assert VpcId and PrivateSubnetIds pairing in Rules")
        rules_json = json.dumps(rules)
        self.assertIn("VpcId", rules_json)
        self.assertIn("PrivateSubnetIds", rules_json)

    def test_no_long_lived_keys_or_static_secrets(self):
        forbidden = [
            r"AWS::IAM::User\b",
            r"AWS::IAM::AccessKey\b",
            r"\bAWS_ACCESS_KEY_ID\b",
            r"\bAWS_SECRET_ACCESS_KEY\b",
        ]
        for pat in forbidden:
            self.assertIsNone(re.search(pat, RAW_TEXT), f"Forbidden credential pattern matched: {pat}")
        for logical, res in DOC["Resources"].items():
            self.assertNotEqual(res["Type"], "AWS::SecretsManager::Secret", f"{logical} must not embed a static secret")

    def test_outputs_have_no_secrets(self):
        outputs = DOC["Outputs"]
        for key in ("ClusterName", "ClusterEndpoint", "DatabaseEndpoint", "Namespace", "KubeconfigCommand", "InstallSummary"):
            self.assertIn(key, outputs)
        out_json = json.dumps(outputs)
        self.assertNotIn("SetupCode", out_json)
        self.assertNotIn("MasterUserSecret", out_json)
        self.assertNotIn("Password", out_json)

    def test_every_iam_role_honors_guardrails(self):
        roles = {k: v for k, v in DOC["Resources"].items() if v["Type"] == "AWS::IAM::Role"}
        self.assertGreaterEqual(len(roles), 5)
        for logical, res in roles.items():
            props = res["Properties"]
            self.assertEqual(props.get("Path"), {"Ref": "IamRolePath"}, f"{logical} missing IamRolePath")
            self.assertEqual(
                props.get("PermissionsBoundary"),
                {"Fn::If": ["HasPermissionsBoundary", {"Ref": "IamPermissionsBoundary"}, {"Ref": "AWS::NoValue"}]},
                f"{logical} missing PermissionsBoundary wiring",
            )
            role_name = props.get("RoleName")
            self.assertIsInstance(role_name, dict, f"{logical} must set RoleName with Fn::Sub")
            sub_val = role_name.get("Fn::Sub", "")
            self.assertTrue(
                sub_val.startswith("${IamNamePrefix}${Name}-"),
                f"{logical} RoleName {sub_val!r} must start with '${{IamNamePrefix}}${{Name}}-'",
            )
            # Max 9 (prefix) + 20 (Name) + suffix <= 64
            suffix_len = len(sub_val) - len("${IamNamePrefix}${Name}")
            self.assertLessEqual(29 + suffix_len, 64, f"{logical} RoleName can exceed 64 chars")
            tags = {t["Key"]: t["Value"] for t in props.get("Tags", [])}
            self.assertEqual(tags.get("Installation"), {"Ref": "Name"}, f"{logical} missing Installation tag")

    def test_eks_cluster_addons_and_pod_identity(self):
        cluster = DOC["Resources"]["Cluster"]["Properties"]
        self.assertEqual(cluster["Version"], "1.35")
        self.assertEqual(cluster["AccessConfig"]["AuthenticationMode"], "API_AND_CONFIG_MAP")

        ng = DOC["Resources"]["NodeGroup"]["Properties"]
        self.assertEqual(ng["InstanceTypes"], ["t3.large"])
        self.assertEqual(ng["ScalingConfig"], {"MinSize": 1, "DesiredSize": 1, "MaxSize": 2})

        addons = {
            r["Properties"]["AddonName"]: r["Properties"]
            for r in DOC["Resources"].values()
            if r["Type"] == "AWS::EKS::Addon"
        }
        self.assertEqual(
            set(addons.keys()),
            {"vpc-cni", "kube-proxy", "coredns", "eks-pod-identity-agent", "aws-ebs-csi-driver"},
        )
        cni_cfg = json.loads(addons["vpc-cni"]["ConfigurationValues"])
        self.assertEqual(cni_cfg.get("enableNetworkPolicy"), "true")

        pod_id = DOC["Resources"]["EbsCsiPodIdentity"]["Properties"]
        self.assertEqual(pod_id["Namespace"], "kube-system")
        self.assertEqual(pod_id["ServiceAccount"], "ebs-csi-controller-sa")
        ebs_trust = json.dumps(DOC["Resources"]["EbsCsiRole"]["Properties"]["AssumeRolePolicyDocument"])
        self.assertIn("pods.eks.amazonaws.com", ebs_trust)
        self.assertIn("sts:AssumeRole", ebs_trust)
        self.assertIn("sts:TagSession", ebs_trust)

        access = DOC["Resources"]["InstallerAccessEntry"]["Properties"]
        self.assertEqual(access["ClusterName"], {"Ref": "Cluster"})
        self.assertIn("AmazonEKSClusterAdminPolicy", json.dumps(access["AccessPolicies"]))

    def test_rds_security_and_snapshot_policies(self):
        for logical, expected_cond, expected_dp in [
            ("Database", "TakeFinalSnapshot", "Snapshot"),
            ("DatabaseNoSnapshot", "SkipFinalSnapshot", "Delete"),
        ]:
            res = DOC["Resources"][logical]
            self.assertEqual(res["Type"], "AWS::RDS::DBInstance")
            self.assertEqual(res["Condition"], expected_cond)
            self.assertEqual(res["DeletionPolicy"], expected_dp)
            self.assertEqual(res["UpdateReplacePolicy"], "Snapshot")
            props = res["Properties"]
            self.assertEqual(props["Engine"], "postgres")
            self.assertEqual(props["EngineVersion"], "16")
            self.assertEqual(props["DBInstanceClass"], "db.t4g.micro")
            self.assertEqual(str(props["AllocatedStorage"]), "20")
            self.assertEqual(props["StorageType"], "gp3")
            self.assertIs(props["StorageEncrypted"], True)
            self.assertIs(props["PubliclyAccessible"], False)
            self.assertIs(props["ManageMasterUserPassword"], True)
            self.assertEqual(props["DBName"], "acme")
            self.assertEqual(props["MasterUsername"], "acme_admin")
            self.assertEqual(props["BackupRetentionPeriod"], 7)

        db_sg = DOC["Resources"]["DatabaseSecurityGroup"]["Properties"]
        ingress = db_sg["SecurityGroupIngress"]
        self.assertEqual(len(ingress), 1)
        self.assertEqual(ingress[0]["FromPort"], 5432)
        self.assertEqual(ingress[0]["ToPort"], 5432)
        self.assertIn(
            ingress[0]["SourceSecurityGroupId"],
            (
                {"Fn::GetAtt": "Cluster.ClusterSecurityGroupId"},
                {"Fn::GetAtt": ["Cluster", "ClusterSecurityGroupId"]},
            ),
        )
        self.assertNotIn("0.0.0.0/0", json.dumps(ingress))

    def test_installer_lambda_and_codebuild_hardening(self):
        fn_props = DOC["Resources"]["InstallerFunction"]["Properties"]
        self.assertEqual(fn_props["Runtime"], "python3.12")
        zip_code = fn_props["Code"]["ZipFile"]
        self.assertLessEqual(len(zip_code), 4096, f"Inline Lambda ZipFile exceeds 4096 chars ({len(zip_code)})")

        cb = DOC["Resources"]["InstallerProject"]["Properties"]
        self.assertEqual(cb["TimeoutInMinutes"], 60)
        self.assertIs(cb["Environment"]["PrivilegedMode"], False)
        self.assertIn("VpcConfig", cb)
        env_map = {e["Name"]: e["Value"] for e in cb["Environment"]["EnvironmentVariables"]}
        self.assertRegex(env_map["KUBECTL_SHA256"], r"^[0-9a-f]{64}$")
        self.assertRegex(env_map["HELM_SHA256"], r"^[0-9a-f]{64}$")

        buildspec = cb["Source"]["BuildSpec"]
        self.assertIn("sha256sum -c", buildspec)
        self.assertIn("--password-stdin", buildspec)
        self.assertIn("verify-full", buildspec)
        self.assertIn("acme-postgres", buildspec)
        self.assertIn("identityProof", buildspec)
        self.assertIn("CREATE EXTENSION IF NOT EXISTS vector;", buildspec)
        self.assertIn("--force-delete-without-recovery", buildspec)
        self.assertIn("volume-deleted", buildspec)
        self.assertIn("ebs.csi.aws.com/cluster", buildspec)
        self.assertIn("set +x", buildspec)
        self.assertNotIn("--password \"$SETUP_CODE\"", buildspec)
        self.assertNotIn("--set ", buildspec)

        # Validate BuildSpec YAML structure and bash syntax
        bs_doc = yaml.safe_load(buildspec)
        self.assertEqual(bs_doc["version"], 0.2)
        cmds = bs_doc["phases"]["build"]["commands"]
        self.assertEqual(len(cmds), 1)
        syntax = subprocess.run(["bash", "-n"], input=cmds[0], text=True, capture_output=True)
        self.assertEqual(syntax.returncode, 0, f"BuildSpec bash syntax error: {syntax.stderr}")

        # CodeBuild in VPC must be allowed to reach private EKS API on 443
        api_ing = DOC["Resources"]["ClusterApiFromInstaller"]["Properties"]
        self.assertEqual(api_ing["FromPort"], 443)
        self.assertEqual(api_ing["ToPort"], 443)
        self.assertEqual(api_ing["SourceSecurityGroupId"], {"Ref": "InstallerBuildSecurityGroup"})

        # Teardown ordering: Installer must depend on cluster addons/access entry and VPC route
        installer = DOC["Resources"]["Installer"]
        deps = set(installer.get("DependsOn", []))
        for req_dep in ("NodeGroup", "EbsCsiAddon", "EbsCsiPodIdentity", "InstallerAccessEntry", "ClusterApiFromInstaller"):
            self.assertIn(req_dep, deps, f"Installer must DependsOn {req_dep} for clean teardown")
        self.assertIn("PrivateDefaultRoute", json.dumps(installer["Properties"]))


class ExtractedLambdaHandlerTests(unittest.TestCase):
    def setUp(self):
        self.cb_server = _CfnCallbackServer()
        self.sm_client = mock.MagicMock()
        self.cb_client = mock.MagicMock()

        class FakeClientError(Exception):
            def __init__(self, code, message="err"):
                super().__init__(message)
                self.response = {"Error": {"Code": code, "Message": message}}

        self.FakeClientError = FakeClientError
        self.sm_client.create_secret.return_value = {
            "ARN": "arn:aws:secretsmanager:us-east-2:123456789012:secret:northwind-setup-abc123"
        }
        self.cb_client.start_build.return_value = {"build": {"id": "acme-installer:123"}}

        fake_boto3 = types.ModuleType("boto3")

        def client(service_name, *args, **kwargs):
            if service_name == "secretsmanager":
                return self.sm_client
            if service_name == "codebuild":
                return self.cb_client
            raise AssertionError(f"Unexpected boto3 service: {service_name}")

        fake_boto3.client = client
        self.mod = load_inline_lambda_module(fake_boto3)

    def tearDown(self):
        self.cb_server.close()

    def _event(self, req_type, physical_id=None, setup_code="super-secret-code-999"):
        ev = {
            "RequestType": req_type,
            "ResponseURL": self.cb_server.url,
            "StackId": "arn:aws:cloudformation:us-east-2:123456789012:stack/northwind/1111",
            "RequestId": "req-abcdef01-2345-6789",
            "LogicalResourceId": "Installer",
            "ResourceProperties": {
                "ProjectName": "northwind-installer",
                "InstallationName": "northwind",
                "Chart": "acme",
                "Namespace": "globex",
                "SetupCode": setup_code,
            },
        }
        if physical_id is not None:
            ev["PhysicalResourceId"] = physical_id
        return ev

    def test_create_stores_ephemeral_secret_and_starts_codebuild_without_code_in_overrides(self):
        secret_code = "enroll-secret-token-xyz789"
        stdout, stderr = io.StringIO(), io.StringIO()
        with redirect_stdout(stdout), redirect_stderr(stderr):
            self.mod.handler(self._event("Create", setup_code=secret_code), None)

        # Must not log the setup code
        self.assertNotIn(secret_code, stdout.getvalue())
        self.assertNotIn(secret_code, stderr.getvalue())

        # Ephemeral secret created with setup code
        self.sm_client.create_secret.assert_called_once()
        sm_kwargs = self.sm_client.create_secret.call_args.kwargs
        self.assertEqual(sm_kwargs["SecretString"], secret_code)
        self.assertTrue(sm_kwargs["Name"].startswith("northwind-setup-"))

        # CodeBuild started with secret ARN, NEVER plaintext setup code
        self.cb_client.start_build.assert_called_once()
        cb_kwargs = self.cb_client.start_build.call_args.kwargs
        self.assertEqual(cb_kwargs["projectName"], "northwind-installer")
        overrides = {v["name"]: v["value"] for v in cb_kwargs["environmentVariablesOverride"]}
        self.assertEqual(overrides["CFN_REQUEST_TYPE"], "Create")
        self.assertEqual(overrides["CFN_RESPONSE_URL"], self.cb_server.url)
        self.assertEqual(
            overrides["SETUP_CODE_SECRET_ARN"],
            "arn:aws:secretsmanager:us-east-2:123456789012:secret:northwind-setup-abc123",
        )
        self.assertNotIn(secret_code, json.dumps(cb_kwargs))

        # CodeBuild owns sending SUCCESS/FAILED asynchronously on normal Create
        self.assertEqual(len(self.cb_server.requests), 0)

    def test_update_is_noop_and_preserves_physical_id(self):
        existing_pid = "alien-helm-northwind-globex-acme"
        self.mod.handler(self._event("Update", physical_id=existing_pid), None)

        self.sm_client.create_secret.assert_not_called()
        self.cb_client.start_build.assert_not_called()
        self.assertEqual(len(self.cb_server.requests), 1)
        body = self.cb_server.requests[0]["body"]
        self.assertEqual(body["Status"], "SUCCESS")
        self.assertEqual(body["PhysicalResourceId"], existing_pid)

    def test_delete_starts_codebuild_without_secrets(self):
        existing_pid = "alien-helm-northwind-globex-acme"
        self.mod.handler(self._event("Delete", physical_id=existing_pid), None)

        self.sm_client.create_secret.assert_not_called()
        self.cb_client.start_build.assert_called_once()
        cb_kwargs = self.cb_client.start_build.call_args.kwargs
        overrides = {v["name"]: v["value"] for v in cb_kwargs["environmentVariablesOverride"]}
        self.assertEqual(overrides["CFN_REQUEST_TYPE"], "Delete")
        self.assertEqual(overrides["CFN_PHYSICAL_ID"], existing_pid)
        self.assertNotIn("SETUP_CODE_SECRET_ARN", overrides)
        self.assertNotIn("super-secret-code-999", json.dumps(cb_kwargs))
        self.assertEqual(len(self.cb_server.requests), 0)

    def test_create_start_build_failure_cleans_secret_and_scrubs_reason(self):
        secret_code = "very-sensitive-setup-code-42"
        self.cb_client.start_build.side_effect = RuntimeError(
            f"AccessDenied while starting build with {secret_code}"
        )
        self.mod.handler(self._event("Create", setup_code=secret_code), None)

        # Must force-delete ephemeral secret on failure
        self.sm_client.delete_secret.assert_called_once_with(
            SecretId="arn:aws:secretsmanager:us-east-2:123456789012:secret:northwind-setup-abc123",
            ForceDeleteWithoutRecovery=True,
        )
        # Must report FAILED to CloudFormation without leaking setup_code
        self.assertEqual(len(self.cb_server.requests), 1)
        body = self.cb_server.requests[0]["body"]
        self.assertEqual(body["Status"], "FAILED")
        self.assertNotIn(secret_code, body["Reason"])
        self.assertIn("AccessDenied", body["Reason"])

    def test_create_secret_failure_reports_failed_without_leaking_code(self):
        secret_code = "top-secret-enroll-code-77"
        self.sm_client.create_secret.side_effect = RuntimeError(
            f"ThrottlingException while storing {secret_code}"
        )
        self.mod.handler(self._event("Create", setup_code=secret_code), None)

        self.cb_client.start_build.assert_not_called()
        self.sm_client.delete_secret.assert_not_called()
        self.assertEqual(len(self.cb_server.requests), 1)
        body = self.cb_server.requests[0]["body"]
        self.assertEqual(body["Status"], "FAILED")
        self.assertNotIn(secret_code, body["Reason"])
        self.assertIn("ThrottlingException", body["Reason"])

    def test_delete_succeeds_when_codebuild_project_already_absent(self):
        self.cb_client.start_build.side_effect = self.FakeClientError(
            "ResourceNotFoundException", "Project not found"
        )
        existing_pid = "alien-helm-northwind-globex-acme"
        self.mod.handler(self._event("Delete", physical_id=existing_pid), None)

        self.assertEqual(len(self.cb_server.requests), 1)
        body = self.cb_server.requests[0]["body"]
        self.assertEqual(body["Status"], "SUCCESS")
        self.assertEqual(body["PhysicalResourceId"], existing_pid)

    def test_delete_unexpected_error_reports_failed(self):
        self.cb_client.start_build.side_effect = self.FakeClientError(
            "AccessDeniedException", "Not authorized to start build"
        )
        existing_pid = "alien-helm-northwind-globex-acme"
        self.mod.handler(self._event("Delete", physical_id=existing_pid), None)

        self.assertEqual(len(self.cb_server.requests), 1)
        body = self.cb_server.requests[0]["body"]
        self.assertEqual(body["Status"], "FAILED")
        self.assertEqual(body["PhysicalResourceId"], existing_pid)
        self.assertIn("Not authorized", body["Reason"])


suite = unittest.defaultTestLoader.loadTestsFromTestCase(TemplateStructureAndSecurityTests)
suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(ExtractedLambdaHandlerTests))
result = unittest.TextTestRunner(verbosity=2).run(suite)
sys.exit(0 if result.wasSuccessful() else 1)
PY
