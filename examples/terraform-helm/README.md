# terraform-helm

Acme's product, shipped as Terraform that installs Acme's own Helm chart into a Kubernetes cluster
the customer already runs: an API and its Postgres database.

- `api/`: the API. TypeScript on Node 22, using only `node:http` and `pg`.
- `chart/`: Acme's chart, named `acme`, the same as in [helm-chart](../helm-chart). The chart
  reads the API's image from `images.api`.
- `terraform/`: Acme's Terraform. It installs the chart with `helm_release` through the
  customer's kubeconfig. Its [README](terraform/README.md) is the customer's install guide, and it
  ships inside the release.

The chart and the API are described in [helm-chart's README](../helm-chart/README.md). Use this
example when your customers install with Terraform; use helm-chart when they run Helm themselves.

## Get it

You need `git`. Copy the example into a repo of its own, as Acme's repo would be:

<!-- verify -->
```sh
git clone --quiet --depth 1 --branch v2 https://github.com/alienplatform/alien.git alien-examples
cp -R alien-examples/examples/terraform-helm acme
cd acme
git init --quiet && git add -A && git commit --quiet -m "Acme's product"
```

## Add Alien

Not released yet: the `alien` CLI that does this replaces today's `alien`, whose `alien init`
starts a new project from a template instead. This section describes it ahead of that release.

You need Docker with Buildx, the Alien CLI and Bash. From outside the project directory, sign in
and approve the code in your browser.

<!-- verify -->
```sh
alien login
```

Return to the project directory. `alien init` finds the chart and the Terraform folder, writes
`alien.yaml` with both templates and adds the operator to the chart. Read the changes with
`git status` and `git diff` (or `git show` if `alien init` committed them), and commit them if they
aren't yet.

<!-- verify -->
```sh
alien init --non-interactive
git status --short
git diff
cat alien.yaml
git add -A && { git diff --cached --quiet || git commit --quiet -m "Add Alien"; }
```

`alien check` reports that Terraform installs the chart: `chart = var.chart` and
`repository = "oci://${var.registry}/charts"` are the root module's inputs, which the setup page
fills.

<!-- verify -->
```sh
alien check
```

### Publish and send a setup link

<!-- verify -->
```sh
alien release --json
alien links create --group Acme
```

Send the printed link to the customer. Their setup page offers the Terraform files and the
enrollment code, and no Helm command. The page writes `install.auto.tfvars.json` with the inputs it
knows: `registry`, `chart` and `namespace`, `customer_settings` when the release has settings the customer gives at install,
and `identity_proof = true` for a link made with `--runtime eks`, `gke` or `aks`. Terraform asks the customer for what only they know:
the kubeconfig, and the enrollment code at the page's hidden prompt.
[terraform/README.md](terraform/README.md) walks them through it.

The operator then updates the chart for every release you publish, as with helm-chart. Terraform
ignores the chart's version, so the customer's next plan shows no changes.

### Inputs the page fills

The setup page writes these names. Keep them if you change `terraform/`:

| Input | What it is |
| --- | --- |
| `registry` | The chart's registry host and workspace path, as in `oci://<registry>/charts/<chart>` |
| `chart` | The chart's name, `acme` |
| `namespace` | The namespace the customer's environment installs into |
| `customer_settings` | The customer's settings by setting id, `type = any`, default `{}`. Passed to the chart as `customerSettings` beside `identityProof` in one `values` |
| `identity_proof` | `true` for a link made with `--runtime eks`, `gke` or `aks`, so the operator proves its cloud identity when it registers. Default `false` |
| `enrollment_code` | The enrollment code. Sensitive and ephemeral, default `null`, sent through `set_wo` with `set_wo_revision`, so it is in neither state nor a saved plan |

The page also writes `images`, `release_digest` and `enrollment_id`, which this Terraform does not
declare. Terraform warns about them and carries on.
