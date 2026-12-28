# Install Acme with Terraform

This folder is the Terraform Acme ships. It installs Acme's Helm chart into a Kubernetes cluster
you already run, through your own kubeconfig. You need Terraform 1.11 or later (or OpenTofu 1.11
or later, with `tofu` in place of `terraform`), Bash, kubectl and a setup link from Acme.

## Install

Open the setup link, review the release and select **Verify files**. Save both files the page
offers, `terraform.tar.gz` and `install.auto.tfvars.json`, in the same empty directory. The second
file names the chart's registry, the chart and the namespace to install into. It holds no secret.

From that directory, run the page's first command:

```bash
mkdir terraform-install &&
tar -xzf terraform.tar.gz -C terraform-install &&
mv install.auto.tfvars.json terraform-install/ &&
cd terraform-install &&
terraform init
```

Then copy the enrollment code from the page, run the page's second command and paste the code at
the hidden prompt:

```bash
( IFS= read -rs -p 'Enrollment code: ' TF_VAR_enrollment_code && printf '\n' && export TF_VAR_enrollment_code && terraform apply )
```

Terraform asks for `kubeconfig`: the path to the kubeconfig whose current context is the cluster
to install into, such as `~/.kube/config`. To skip the question next time, put it in
`terraform.tfvars`:

```hcl
kubeconfig = "~/.kube/config"
```

Review the plan before approving. Terraform reports
`Value for undeclared variable` for `images`, `release_digest` and `enrollment_id`: the page
writes them for every Terraform install, and this folder does not use them.

For a link made with `--runtime eks`, `gke` or `aks`, the page's file also sets `identity_proof = true`.
The chart passes it to the operator, which proves its cloud identity when it registers.

`main.tf` builds the operator's names (its Helm values, the enrollment setting, the pull Secret and the
operator's namespace) from `local.product`, the product's name in `alien.yaml`. The chart's name, the
setup page's `chart` input, is the same only while the two agree.

The code is needed only on this first apply, and only until it expires. The variable is
ephemeral and the code is sent as a write-only value, so neither the state nor a saved plan holds
it. Helm's release history in the cluster keeps it, already used. Check that the pods are ready
with `kubectl get pods -n <namespace>`, the namespace from `install.auto.tfvars.json`.

Run `terraform apply` again, without the code. Nothing should change.

```bash
terraform apply
```

## Later plans

The Helm provider signs in to the registry and reads the chart on every plan, apply and destroy.
The first install writes the pull Secret `acme-pull` in the operator's namespace,
`<namespace>-acme-operator`, and the operator renews it. From then on Terraform reads that Secret
and signs in with it, so the code is not asked for again. The kubeconfig's user needs the right to
read that Secret. If the operator is down for over an hour, the pull token expires and plans fail
until the operator renews it.

When `<namespace>-acme-operator` is longer than 63 characters, the chart shortens it and ends it with
a short hash. `kubectl get namespaces` shows the name in use.

State holds the one-hour, pull-only token. Protect state, backups and access to Kubernetes Secrets,
and keep them out of Git.

## Change a value

The operator updates Acme and owns the running chart version. After it finishes an update,
`terraform plan` shows no changes. A value edit keeps the version the operator installed. Don't
use `-refresh=false` after an update: Terraform would go back to the version it last saw.

To change the API log level, add `log_level = "debug"` to `terraform.tfvars`, then run the plan
and apply commands.

```bash
terraform plan
terraform apply
```

For a private registry certificate, set `ca_bundle` to the path of its PEM file, and make sure
Terraform and the cluster trust it.

## Destroy

```bash
terraform destroy
```

This removes the Helm release: the API, Postgres and the operator, and the operator's identity,
state and pull Secrets, so a new install needs a new setup link. These stay:

- the namespace and the operator's namespace, `<namespace>-acme-operator` or its shortened form (see
  [Later plans](#later-plans))
- Postgres's volume claim and its volume, and the Secret `acme-postgres` with its password
- the operator's ServiceAccount
- the ConfigMap `acme-live-settings` in the namespace

Keep the password Secret with the claim if you plan to use the data again. To remove the rest,
delete both namespaces. The storage class decides whether the volume is deleted with its claim.
Back up any data you need first.
