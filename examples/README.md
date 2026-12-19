# Alien examples

Each example is a small, complete product that installs for real with the commands in its README.

| Example | What it is |
| --- | --- |
| [helm-chart](./helm-chart) | An API and its Postgres database, shipped as the vendor's own Helm chart into a Kubernetes cluster the customer already runs |
| [terraform-helm](./terraform-helm) | An API and its Postgres database, shipped as the vendor's Terraform that installs the vendor's Helm chart into a Kubernetes cluster the customer already runs |
| [large-helm-app](./large-helm-app) | A documents product with five services, a model, Postgres, RabbitMQ and Valkey in one Helm chart, the stand-in for a large enterprise install |
| [airgapped-helm](./airgapped-helm) | The same documents product with a bundled CPU model, installed and updated at a Kubernetes site with no internet access |

Start with [helm-chart's README](./helm-chart/README.md). It takes you from a copy of the example
to a running install.
