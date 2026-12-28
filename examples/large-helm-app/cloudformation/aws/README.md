# Install Acme on AWS with CloudFormation

Deploy `template.yaml` as a single self-contained AWS CloudFormation stack in any
AWS region. One stack creates an EKS 1.35 cluster and a private encrypted RDS
PostgreSQL 16 database, prepares the database from a Kubernetes Job, and installs
Acme's Helm chart from your vendor's setup link. No local `kubectl`, `helm`, or
pre-published regional Lambda container images are required.

This template enables operator identity proof for EKS. From install onward, the
operator manages chart upgrades. CloudFormation stack updates never downgrade or
overwrite the running Helm release.

This is a small trial installation. It runs one `t3.large` node, one
`db.t4g.micro` PostgreSQL 16 instance with 20 GiB of encrypted `gp3` storage,
and, for a new VPC, one NAT gateway. The node and database each run in a single
Availability Zone.

Budget roughly **$0.30 per hour** in `us-east-2` (Ohio) at on-demand rates with
standard EKS support and low traffic, plus a few minutes of `BUILD_GENERAL1_SMALL`
CodeBuild runtime during stack creation and deletion. Allow roughly **20–40
minutes** for stack creation and **15–30 minutes** for stack deletion. These are
estimates; check the [AWS Pricing Calculator](https://calculator.aws/) for your
region, storage, CloudWatch logs, NAT traffic, public IPv4 address, Secrets
Manager, and snapshots. Charges continue while the cluster is idle and during
deletion, and a failed stack can leave resources until rolled back or deleted.

## Parameters

| Parameter | Default | Description |
| --- | --- | --- |
| `Registry` | *(required)* | Registry host and workspace path between `oci://` and `/charts/` in the setup command (for example `registry.example.com/v-acme`). |
| `Chart` | *(required)* | Project and chart name at the end of the chart address (for example `acme`). |
| `Namespace` | *(required)* | Dedicated Kubernetes namespace from the setup command. Deleted on stack removal. |
| `SetupCode` | *(required, `NoEcho`)* | Single-use enrollment code from the setup command. |
| `Name` | *(required)* | Unique installation name (3–20 lowercase letters and digits, starting with a letter). Names the EKS cluster, RDS instance, and `Installation` tag. |
| `VpcId` | `""` | Existing VPC ID. Leave empty with `PrivateSubnetIds` to create a new VPC. |
| `PrivateSubnetIds` | `""` | Comma-separated list of 2+ existing private subnet IDs in different Availability Zones inside `VpcId`. Must be set together with `VpcId` or both omitted. |
| `DeletionProtection` | `"true"` | Blocks accidental RDS deletion. Update to `"false"` before deleting the stack. |
| `FinalSnapshot` | `"true"` | Controls whether RDS takes a final snapshot on stack deletion (`DeletionPolicy: Snapshot` vs `Delete`). Choose at stack creation. |
| `IamRolePath` | `"/"` | IAM path applied to every IAM role created by this stack. |
| `IamPermissionsBoundary` | `""` | Optional ARN of an existing IAM permissions boundary attached to every IAM role created by this stack. |
| `IamNamePrefix` | `""` | Optional prefix (up to 9 IAM-safe characters) applied to every IAM role name so generated names stay under IAM's 64-character limit. |

## Network requirements

By default, leaving `VpcId` and `PrivateSubnetIds` empty creates a `10.40.0.0/16`
VPC with two public subnets (`10.40.32.0/24`, `10.40.33.0/24`), two private
subnets (`10.40.0.0/20`, `10.40.16.0/20`) across the first two Availability
Zones, an Internet Gateway, and a single NAT Gateway. Public subnets are tagged
`kubernetes.io/role/elb=1` and private subnets are tagged
`kubernetes.io/role/internal-elb=1`.

To deploy into an existing VPC, supply both `VpcId` and `PrivateSubnetIds`:

- Provide at least two private subnets in different Availability Zones in the
  target region.
- Enable VPC DNS resolution and DNS hostnames (`enableDnsSupport` and
  `enableDnsHostnames`).
- Ensure private subnets have outbound HTTPS access (via NAT gateway or VPC
  endpoints) to AWS APIs (`eks`, `ec2`, `secretsmanager`, `logs`),
  `truststore.pki.rds.amazonaws.com`, `dl.k8s.io`, `get.helm.sh`, container
  image registries, and your vendor's chart registry.
- Tag private subnets with `kubernetes.io/role/internal-elb=1` (and public
  subnets with `kubernetes.io/role/elb=1` if you later expose an external load
  balancer). Acme uses port-forwarding by default and creates no load balancer.
- If your VPC uses a Gateway S3 endpoint without a NAT gateway and restricts the
  endpoint policy to your AWS organization, permit `s3:PutObject` to
  `arn:aws:s3:::cloudformation-custom-resource-response-*` (or the regional
  CloudFormation callback bucket) so the custom resource can deliver its status
  callback.

## Launch the stack

Open your vendor's setup link and note the registry path, chart name, namespace,
and enrollment code. Deploy from the AWS CloudFormation console (uploading
`template.yaml` or using a **Launch with CloudFormation** link) or with the AWS
CLI:

```bash
read -rsp 'Setup code: ' SETUP_CODE
echo

aws cloudformation create-stack \
  --region us-east-2 \
  --stack-name northwind \
  --template-body file://template.yaml \
  --capabilities CAPABILITY_NAMED_IAM \
  --tags Key=owner,Value=platform \
  --parameters \
    ParameterKey=Name,ParameterValue=northwind \
    ParameterKey=Registry,ParameterValue=registry.example.com/v-acme \
    ParameterKey=Chart,ParameterValue=acme \
    ParameterKey=Namespace,ParameterValue=globex \
    ParameterKey=SetupCode,ParameterValue="$SETUP_CODE"

unset SETUP_CODE
aws cloudformation wait stack-create-complete --region us-east-2 --stack-name northwind
```

Stack-level `--tags` propagate to supported AWS resources alongside the stack's
own `Installation=<Name>` tag. When automating stack deployment across accounts,
pass a dedicated CloudFormation service role (`--role-arn`) whose trust policy
enforces an `sts:ExternalId` condition rather than using long-lived credentials.

## Verify the installation

Read the stack outputs and inspect the cluster:

```bash
aws cloudformation describe-stacks \
  --region us-east-2 \
  --stack-name northwind \
  --query 'Stacks[0].Outputs' --output table

aws eks update-kubeconfig --region us-east-2 --name northwind
kubectl get pods -n globex
kubectl -n globex port-forward service/acme-web 8080:80
```

Open `http://localhost:8080` and confirm the environment shows as running in the
dashboard.

## Security and operations notes

- **No IAM users or static cloud keys:** Every component uses short-lived IAM
  role credentials (`AWS::IAM::Role`), EKS Pod Identity for `aws-ebs-csi-driver`,
  and an EKS Access Entry (`AWS::EKS::AccessEntry`) scoped solely to this
  cluster.
- **Setup code handling:** `SetupCode` is marked `NoEcho: true`. On `Create`,
  the inline Lambda stores it in an ephemeral Secrets Manager secret
  (`${Name}-setup-*`) rather than passing it in CodeBuild plaintext environment
  overrides. CodeBuild reads the secret, logs into the OCI registry via
  `--password-stdin`, writes a `0600` values file, immediately force-deletes the
  ephemeral secret (`--force-delete-without-recovery`), and deletes its working
  directory on exit. Error messages sent to CloudFormation are scrubbed so
  `SetupCode` never appears in stack events, outputs, or logs.
- **Verified installer binaries:** CodeBuild downloads pinned `kubectl` and
  `helm` releases and verifies exact SHA-256 checksums (`sha256sum -c`) before
  running them.
- **Database isolation and TLS:** RDS PostgreSQL 16 is private
  (`PubliclyAccessible: false`), encrypted at rest (`StorageEncrypted: true`),
  uses an AWS-managed master password in Secrets Manager, and permits TCP 5432
  only from the EKS cluster security group. The `prepare-postgres` Job connects
  with `PGSSLMODE=verify-full` and the AWS regional RDS CA bundle, enables
  `pgvector`, creates the non-superuser `acme` role with a generated 32-character
  alphanumeric password stored in `acme-postgres`, and deletes the
  `db-bootstrap` namespace as soon as the Job succeeds.
- **Operator owns upgrades after install:** When you update the CloudFormation
  stack (for example to change `DeletionProtection` or tags), the custom
  resource Lambda returns `SUCCESS` immediately while preserving its
  `PhysicalResourceId` and never invokes CodeBuild or `helm upgrade`.
- **IAM guardrails:** `IamRolePath`, `IamPermissionsBoundary`, and
  `IamNamePrefix` are wired onto all five IAM roles created by the stack
  (cluster, node group, EBS CSI Pod Identity, installer Lambda, and installer
  CodeBuild).

## Delete the stack and what remains

Back up any data you want to keep before deleting the stack. With the default
`DeletionProtection=true`, disable deletion protection in a stack update first:

```bash
aws cloudformation update-stack \
  --region us-east-2 \
  --stack-name northwind \
  --use-previous-template \
  --capabilities CAPABILITY_NAMED_IAM \
  --parameters \
    ParameterKey=Name,UsePreviousValue=true \
    ParameterKey=Registry,UsePreviousValue=true \
    ParameterKey=Chart,UsePreviousValue=true \
    ParameterKey=Namespace,UsePreviousValue=true \
    ParameterKey=SetupCode,UsePreviousValue=true \
    ParameterKey=VpcId,UsePreviousValue=true \
    ParameterKey=PrivateSubnetIds,UsePreviousValue=true \
    ParameterKey=DeletionProtection,ParameterValue=false \
    ParameterKey=FinalSnapshot,UsePreviousValue=true \
    ParameterKey=IamRolePath,UsePreviousValue=true \
    ParameterKey=IamPermissionsBoundary,UsePreviousValue=true \
    ParameterKey=IamNamePrefix,UsePreviousValue=true

aws cloudformation wait stack-update-complete --region us-east-2 --stack-name northwind
aws cloudformation delete-stack --region us-east-2 --stack-name northwind
aws cloudformation wait stack-delete-complete --region us-east-2 --stack-name northwind
```

During deletion, CloudFormation runs the custom resource `Delete` path while the
EKS cluster, EBS CSI driver, and VPC NAT routes are still active:

1. CodeBuild uninstalls the Helm release (`helm uninstall`).
2. It deletes the RabbitMQ PVC (`data-<Chart>-rabbitmq-0`), the `db-bootstrap`
   namespace (if present), and the release namespace.
3. It waits until every EBS volume tagged `Installation=<Name>` and
   `ebs.csi.aws.com/cluster=true` reaches `deleted` before returning `SUCCESS`.
4. CloudFormation then deletes the EKS addons, node group, cluster, RDS
   instance, installer resources, and created VPC (if any).

What remains after stack deletion:

- **RDS final snapshot:** When `FinalSnapshot="true"` (the default), RDS retains
  a billable final snapshot. Delete it in RDS when you no longer need it.
- **Existing VPC:** When `VpcId` and `PrivateSubnetIds` were supplied, the VPC,
  subnets, routes, and gateways are untouched.

## Validate locally

Without AWS credentials, run the template linter, structural/security checks,
and extracted Lambda unit tests:

```bash
./test-template.sh
```
