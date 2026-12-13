# Install Acme on AWS

Use this directory as a Terraform root. One apply creates an EKS cluster
and a private RDS PostgreSQL 16 database, prepares the database from a
Kubernetes Job and installs the chart from your vendor's setup link.
This root enables operator identity proof for EKS. The operator manages
chart versions after the install.

This is a small trial installation. It runs one `t3.large` node, one
`db.t4g.micro` database with 20 GiB of encrypted storage and, for a new
VPC, one NAT gateway. The two model containers together request 550 millicores
and 896 MiB. Allow room for the other eight workloads, the operator,
the EKS add-ons and a second model pod during an update. The node and
database each run in a single zone.

Budget roughly **$0.30 per hour** in Ohio at on-demand rates with standard
EKS support and low traffic. Allow roughly **20–40 minutes** for creation
and **15–30 minutes** for removal. These are estimates. Check the
[AWS calculator](https://calculator.aws/) for your region, storage,
logs, network traffic, public IPv4 address, Secrets Manager and backups.
Charges continue while the cluster is idle and while resources are being
deleted. A failed apply can leave running resources.

## Before you start

Use Terraform 1.17 or OpenTofu 1.13, AWS CLI v2 and kubectl. You can use
`tofu` in place of `terraform`. Select the region and AWS identity you
intend to use. The CLI and the AWS provider must use the same identity.
It needs permission to list EKS clusters, manage networking, EKS, EC2, IAM roles and
policies, logs and RDS, and to read the RDS-managed secret. The cluster
creator gets administrator access. The Kubernetes API has a public
endpoint with IAM authentication. The nodes and database have no public
addresses.

Open the setup link. For a Helm command with
`oci://registry.example.com/v-acme/charts/acme` and `--namespace globex`,
create `terraform.tfvars` here with the following values. Choose a unique
installation name of 3 to 20 lowercase letters and digits, beginning
with a letter. Use a dedicated namespace. Terraform deletes it on destroy.

```hcl
region    = "us-east-2"
name      = "northwind"
registry  = "registry.example.com/v-acme"
chart     = "acme"
namespace = "globex"
```

By default the root creates a VPC with two private and two public subnets.
The example leaves the VPC’s default security group as AWS created it and attaches nothing to it. If your policy requires an empty group, remove its rules after apply.

To reuse a VPC, add both inputs below. Use private subnets in at least two
availability zones in the selected region, with VPC DNS resolution and
hostnames enabled and outbound access to AWS services, the registries and
the vendor. The root leaves the existing routes, gateways and tags alone.
Use `kubernetes.io/role/internal-elb=1` for private subnet discovery by
internal load balancers. Public subnets use `kubernetes.io/role/elb=1`.
Acme uses port forwarding and needs no load balancer.

```hcl
vpc_id             = "vpc-01abcdef23456789a"
private_subnet_ids = ["subnet-01abcdef23456789a", "subnet-02abcdef23456789a"]
```

Optional account settings apply to new resources.

| Input | Default | Use |
| --- | --- | --- |
| `iam_role_path` | `/` | Path for the cluster, node and EBS roles and the EBS policy. |
| `iam_permissions_boundary` | `null` | ARN of an existing permissions boundary for all three roles. |
| `iam_name_prefix` | `""` | Up to nine characters, including any separator, for role and policy names. |
| `tags` | `{}` | Extra AWS tags, including on RabbitMQ's disk. The installation name always sets `Installation`. |

## Install and check

Run these commands in Bash. At the hidden prompt, paste the value of
`acme-operator.enrollment.code` from the Helm command. Keep the same input
for future runs, even after the code expires.

```bash
aws sts get-caller-identity
terraform init
read -rsp 'Setup code: ' TF_VAR_setup_code
echo
export TF_VAR_setup_code
terraform apply
aws eks update-kubeconfig --region us-east-2 --name northwind
kubectl get pods -n globex
kubectl get job -n db-bootstrap
terraform apply
terraform plan -detailed-exitcode
```

Use your region, name and namespace in the checks. The Job should be
complete and the pods ready. Check for Running in the dashboard. The
second apply should change nothing. A clean plan exits with 0. Check
again after the operator installs the next release. To open Acme, run
`kubectl -n globex port-forward service/acme-web 8080:80` and visit
[localhost](http://localhost:8080).

Helm downloads the chart even on the first plan. Terraform lists EKS
clusters in your region first. When the cluster is absent it uses the
setup login and selects the newest chart. On later plans it reads
`acme-pull` for the registry login. Terraform ignores changes to the chart
version so the operator controls upgrades. If the operator updates Acme
after you save a plan, make a fresh plan before applying it.
If the operator stops renewing the token for
over an hour, restore the operator before planning again.

## Database and credentials

The Job connects with `sslmode=verify-full` using the regional RDS CA
bundle, creates the vector extension and grants the `acme` login permission
to create objects in the public schema. Acme uses the same TLS checks
and its own password. The chart's NetworkPolicies restrict incoming
traffic and allow outbound Postgres connections. The database security
group permits port 5432 from the EKS nodes.

RDS manages the administrator password in Secrets Manager. Terraform
reads it ephemerally and writes it to a Kubernetes Secret in
`db-bootstrap` using a write-only field. That Secret remains in the cluster
until destroy and holds the bootstrap copy even after RDS rotates the
password. To retry a failed Job after fixing the cause, run
`terraform apply -replace=kubernetes_secret_v1.bootstrap` to refresh the
credentials and rerun the Job.

State contains the application password, setup code and, after renewal,
the pull credential. Helm release history contains the setup code.
Protect state, backups, saved plans, local Helm credentials and access to
Secrets in both namespaces. Keep these out of Git.

## Remove the installation

Destroy deletes the cluster, including the namespace and queued work.
Back up what you need first. The default `deletion_protection = true`
blocks database deletion. Before starting destroy, add
`deletion_protection = false` to `terraform.tfvars` and apply it. By default
`final_snapshot = true` keeps a billable final RDS snapshot. Only set it
to `false` before that apply if you intend to discard the database.

```bash
terraform apply
terraform destroy
```

Terraform removes the release, then the RabbitMQ claim. The default
encrypted gp3 StorageClass uses the Delete reclaim policy. Terraform
waits for the tagged EBS volumes to disappear before removing the
driver. If the wait fails, check the EBS CSI controller and the volume
in EC2 before retrying destroy. Look for the final snapshot under
`final-northwind-` in RDS and delete it when no longer needed. An existing
VPC and its original resources stay in your account.
