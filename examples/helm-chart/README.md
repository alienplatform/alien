# helm-chart

Acme's product, shipped as a Helm chart into a Kubernetes cluster the customer already runs: an
API and its Postgres database.

- `api/`: the API. TypeScript on Node 22, using only `node:http` and `pg`.
- `chart/`: Acme's own chart, named `acme`. The API as a Deployment and Service, Postgres as a
  StatefulSet and Service. The chart reads the API's image from `images.api`.

Everything here is the product as it is before Alien. [Add Alien](#add-alien) shows what
`alien init` adds.

## The API

| Route | What it does |
| --- | --- |
| `GET /healthz` | `200 ok` when Postgres answers `select 1`, `503` otherwise and while it starts |
| `GET /items` | The stored items, oldest first |
| `POST /items` `{"name": "..."}` | Stores an item and returns it with `201` |
| `POST /internal/reindex` `{"repoId": "..."}` | Logs `reindex repo=<repoId>` once and returns `202` |

It writes one line per request to stdout: `method=GET path=/items?x=1 status=200 duration_ms=3`.
It reads its configuration from the environment: `DATABASE_URL`, `PGPASSWORD` (the database
password, kept out of the URL so any characters work), `PORT` (default `8080`) and `LOG_LEVEL`
(`debug`, `info`, `warn` or `error`; default `info`). At start it waits up to two
minutes for Postgres and creates its table, logging one line per attempt; meanwhile every route
answers `503`, so the readiness probe holds traffic back. It exits only if Postgres is still not
there after two minutes.

Run its tests against a real Postgres in Docker:

```sh
cd api && npm ci && npm test
```

Check that the chart lints and renders as described here (needs `helm`):

```sh
./test-chart.sh
```

## Get it

You need `git`. Copy the example into a repo of its own, as Acme's repo would be:

<!-- verify -->
```sh
git clone --quiet --depth 1 --branch v2 https://github.com/alienplatform/alien.git alien-examples
cp -R alien-examples/examples/helm-chart acme
cd acme
git init --quiet && git add -A && git commit --quiet -m "Acme's product"
```

## Install

You need `docker`, `helm`, `kubectl` and a cluster. `registry.example.com` stands for a registry
your cluster can pull from: use yours.

Build the API's image, push it and install the chart:

<!-- verify -->
```sh
docker build -t registry.example.com/acme/api:1 api
docker push registry.example.com/acme/api:1
helm install acme ./chart --namespace acme --create-namespace \
  --set images.api=registry.example.com/acme/api:1
kubectl -n acme rollout status deployment/acme-api --timeout=5m
```

Check it: the API answers, and an item it stores reads back:

<!-- verify -->
```sh
kubectl -n acme port-forward service/acme-api 8080:80 >/dev/null &
forward=$!
curl -fsS --retry 10 --retry-connrefused --retry-delay 1 localhost:8080/healthz
curl -fsS -X POST localhost:8080/items -d '{"name": "first"}'
curl -fsS localhost:8080/items | grep '"first"'
kill $forward
```

## Update

Build a new image and upgrade. Postgres keeps its data and its generated password:

<!-- verify -->
```sh
docker build -t registry.example.com/acme/api:2 api
docker push registry.example.com/acme/api:2
helm upgrade acme ./chart --namespace acme --reuse-values \
  --set images.api=registry.example.com/acme/api:2
kubectl -n acme rollout status deployment/acme-api --timeout=5m
```

## Remove

Uninstalling keeps Postgres's volume and the Secret holding its password, so a mistaken uninstall
loses nothing. To remove everything, delete them and the namespace too:

<!-- verify -->
```sh
helm uninstall acme --namespace acme --wait
kubectl -n acme delete secret acme-postgres
kubectl -n acme delete pvc -l app.kubernetes.io/instance=acme,app.kubernetes.io/component=postgres
kubectl delete namespace acme
```

## Add Alien

Not released yet: the `alien` CLI that does this replaces today's `alien`, whose `alien init`
starts a new project from a template instead. This section describes it ahead of that release.

You need `alien`. Sign in: `alien login` shows a code and opens the browser; enter the code there
and choose your workspace:

<!-- verify -->
```sh
alien login
```

`alien init` writes `alien.yaml`, adds the operator chart, served from your workspace, as a
dependency in `chart/Chart.yaml`, and adds its pull secret to `chart/values.yaml`. The address it
writes is your workspace's own. Read the diff and commit it:

<!-- verify -->
```sh
alien init
git diff
git add -A && git commit --quiet -m "Alien"
```

Your workspace does not serve the operator chart yet, so `helm dependency build` cannot pull it
until that lands. Installing through an Alien release comes with `alien release`.

Have a setup link? [Install the release with Terraform](terraform/README.md).

## Argo CD and other renderers

The chart generates Postgres's password once and reads it back from the cluster on every
`helm upgrade`. A tool that renders with `helm template`, such as Argo CD, cannot read it back and
would generate a new password on every sync. There, create the Secret once and point the chart at
it:

```sh
kubectl -n acme create secret generic acme-postgres-password \
  --from-literal=password="$(openssl rand -hex 24)"
```

and set the value `postgres.existingSecret=acme-postgres-password`. The password may hold any
characters. The chart then generates no Secret.
