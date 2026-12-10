# helm-chart

Acme's product, shipped as a Helm chart into a Kubernetes cluster the customer already runs: an
API and its Postgres database.

- `src/`: the API. TypeScript on Node 22, using only `node:http` and `pg`.
- `chart/`: Acme's own chart, named `acme`. The API as a Deployment and Service, Postgres as a
  StatefulSet and Service. The chart reads the API's image from `images.api`.
- `alien.yaml`, the `acme-operator` dependency in `chart/Chart.yaml` and the pull secret in
  `chart/values.yaml`: what `alien init` added. Everything else is the product as it was before
  Alien.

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
cd src && npm ci && npm test
```

Check that the chart lints and renders as described here (needs `helm`):

```sh
./test-chart.sh
```

## Ship it with Alien

The blocks marked `<!-- verify -->` are run exactly as written, in an empty account, to prove this
README.

Copy the example into a repo of its own, as Acme's repo would be:

<!-- verify -->
```sh
git clone --quiet --depth 1 --branch v2 https://github.com/alienplatform/alien.git alien-examples
cp -R alien-examples/examples/helm-chart acme
cd acme
git init --quiet && git add -A && git commit --quiet -m "Acme's product"
```

Sign in to your workspace:

```sh
alien login
```

Add Alien. The copy already has what `alien init` writes, so init changes only the operator
dependency's address in `chart/Chart.yaml`, to your workspace's, and running it again changes
nothing:

<!-- verify -->
```sh
alien init
git diff
git add -A && git commit --quiet --allow-empty -m "Alien"
alien init
git diff --exit-code
```

Check the chart: the operator chart comes from your workspace's address.

<!-- verify -->
```sh
helm dependency build chart
helm lint --strict chart --set images.api=acme/api:1
helm template acme chart --set images.api=acme/api:1 >/dev/null
```

## Release, install, update and remove

> These blocks land with `alien release`. Until then they are not marked and not run.

Publish the first release. It builds the API's image from `src/` and publishes the chart with the
operator to your workspace:

```sh
alien release
```

Create a deployment in the dashboard and send its setup link to the customer. The link shows the
customer's one command, with your workspace's address and the link's code:

```sh
helm install acme oci://<your deploy address>/charts/acme --namespace acme --create-namespace \
  --set acme-operator.enrollment.code=<code>
kubectl -n acme rollout status deployment/acme-api
```

The operator registers and the deployment shows as running in the dashboard. Try the app:

```sh
kubectl -n acme port-forward service/acme-api 8080:80 &
curl -s localhost:8080/healthz
curl -s -X POST localhost:8080/items -d '{"name": "first"}'
curl -s localhost:8080/items
```

Update: change the API and publish a second release. The operator installs it; Postgres keeps its
data and its generated password:

```sh
alien release
kubectl -n acme rollout status deployment/acme-api
curl -s localhost:8080/items
```

Run Acme's own operation, `reindex-repo`, declared in `alien.yaml`. The API logs
`reindex repo=<id>` once:

```sh
acmectl operation reindex-repo --repo-id 42
kubectl -n acme logs deployment/acme-api | grep 'reindex repo=42'
```

### Remove

```sh
helm uninstall acme --namespace acme
```

Uninstalling keeps three things, so a mistaken uninstall loses nothing and the same `helm install`
finds them again:

- the operator's namespace, `acme-acme-operator` (`<release namespace>-<name>-operator`), with the
  operator's key. Deleting it forgets the operator: the next install registers a new one, with a new
  setup link;
- Postgres's volume (its PVC) and the Secret holding its password, in `acme`.

To remove everything:

```sh
kubectl delete namespace acme-acme-operator
kubectl -n acme delete secret acme-postgres
kubectl -n acme delete pvc -l app.kubernetes.io/instance=acme,app.kubernetes.io/component=postgres
kubectl delete namespace acme
```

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
