# Alien

Alien provides infrastructure for deploying and operating software in remote environments at scale, like your customers' cloud accounts. This lets your software run close to sensitive data, private networks, local resources, and latency-critical workloads.

## How it works

You keep the Helm chart, Terraform, or CloudFormation you already run in production. Add one `alien.yaml` file at the root of your repository and wire in the operator:

```yaml
version: 1
name: acme

templates:
  helm: ./chart

images:
  api:
    build: ./api

operations:
  support:
    use: kubernetes
```

```sh
alien login
alien prepare
git add -A && git commit -m "Add Alien"
alien check
alien release
alien links create --group northwind --expires 7d
```

1. **You ship a signed release.** `alien release` builds or copies your images, packs your templates, signs the release manifest with your root key, and publishes it to your registry.
2. **Your customer deploys once.** Send a branded setup link (`deploy.acme.com`). The customer reviews your templates and permissions, fills in their settings and secrets (passwords stay in their own terminal and cluster), and deploys with their own Helm or Terraform.
3. **The operator runs updates and operations.** Inside the customer's environment, the operator connects out over HTTPS, verifies every release signature against your root public key, and applies updates and owner-approved operations with no inbound access.

For a small data plane or an edge cache, [Alien Primitives](https://github.com/alienplatform/primitives) generates Terraform, CloudFormation, and Helm charts from TypeScript. For a full application, keep your own Terraform or Helm chart and add Alien directly, adopting individual primitives one at a time where they help. Never rewrite a full app into Primitives.

## Install the CLI

```sh
curl -fsSL https://app.alien.dev/cli | sh
```

Read the full v2 documentation at [staging.alien.dev/docs](https://staging.alien.dev/docs).

## Examples

Each example is a complete product that deploys for real from its README:

| Example | What it is |
| --- | --- |
| [examples/helm-chart](examples/helm-chart) | An API and its Postgres database in one Helm chart, deployed into a Kubernetes cluster the customer already runs |
| [examples/terraform-helm](examples/terraform-helm) | The same product, shipped as Terraform that deploys its Helm chart |
| [examples/large-helm-app](examples/large-helm-app) | A larger enterprise product: five services, a bundled CPU model, Postgres, RabbitMQ, and Valkey in one Helm chart |
| [examples/airgapped-helm](examples/airgapped-helm) | The same enterprise product deployed and updated at a Kubernetes site with no internet access |

Start with [examples/helm-chart](examples/helm-chart/README.md) or browse [examples/README.md](examples/README.md).

## License and security

Licensed under the [Functional Source License, Version 1.1, Apache 2.0 Future License](LICENSE.md).
Security reports: [SECURITY.md](SECURITY.md).
