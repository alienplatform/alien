# Install Acme with Terraform

Use this directory as a root configuration for an existing Kubernetes cluster.
The vendor must have published Acme and sent you a setup link. You can also
run these commands with `tofu` in place of `terraform`.

## Install

Open the setup link and use its Helm command to fill in `terraform.tfvars`.
Use Terraform to install the release. This example uses
`oci://registry.example.com/v-acme/charts/acme` and `--namespace globex`.

```hcl
kubeconfig = "~/.kube/config"
registry   = "registry.example.com/v-acme"
chart      = "acme"
namespace  = "globex"
```

If the setup command includes `identityProof.enabled=true` (EKS, GKE and AKS
links), add `identity_proof = true` to `terraform.tfvars`. Otherwise, leave it unset.

Check the kubeconfig's current context. Give Terraform permission to read
the `acme-pull` Secret in the release namespace.
Helm installs the newest chart on the first apply. The operator manages
versions after that. For a private CA, set `ca_bundle` to its PEM file path
and make sure Terraform and the cluster trust the registry certificate.

Run these commands in Bash. Paste the value of `acme-operator.enrollment.code`
from the setup command at the hidden prompt. Keep that same input for later runs,
even after the code expires.

```bash
terraform init
read -rsp 'Setup code: ' TF_VAR_setup_code
echo
export TF_VAR_setup_code
terraform apply
```

Check that the API and Postgres pods are ready with `kubectl get pods -n globex`.

Run `terraform apply` again. Nothing should change.

```bash
terraform apply
```

A clean plan exits with 0.

```bash
terraform plan -detailed-exitcode
```

Protect state, backups, saved plans and access to Kubernetes Secrets.
Terraform stores the setup code and reads the pull credential into state.
Helm stores the code in release history. Marking the input sensitive hides
it in normal output. Keep these files and credentials out of Git.

## Change a value

After the operator finishes an update, run `terraform plan` again. Expect
no changes. A value edit keeps the version the operator installed. Don't use
`-refresh=false` after an update. Terraform would go back to the version it
last saw.

To change the API log level, add `log_level = "debug"`
to `terraform.tfvars` and run the plan and apply commands.

```bash
terraform plan
terraform apply
```

The Helm provider signs in and downloads the chart even for a plan. It uses
the setup code until the operator creates `acme-pull` in the release namespace.
If the operator is down for over an hour, the pull token expires and plans
fail until the operator returns and renews it.

## Destroy

```bash
terraform destroy
unset TF_VAR_setup_code
```

This removes the Helm release, including the API, Postgres and operator workloads.
Both namespaces remain. The release namespace keeps the Postgres volume claim,
its data and password Secret, and the pull Secret. The operator namespace keeps
its service account, identity, state, launch and pull Secrets. Completed launcher
Jobs and their pods may still be present. Keep the database password with the
volume if you plan to use the data again.
