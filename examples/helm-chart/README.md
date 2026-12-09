# helm-chart

> **Note:** this folder holds the product without its Alien integration yet. `alien init` adds
> `alien.yaml`, the operator dependency in `chart/Chart.yaml` and the pull secret in
> `chart/values.yaml` (the files listed under `alien_files` in `example.yaml`).

Acme's product, shipped as a Helm chart into a Kubernetes cluster the customer already runs: an
API and its Postgres database.

- `src/`: the API. TypeScript on Node 22, using only `node:http` and `pg`.
- `chart/`: Acme's own chart, named `acme`. The API as a Deployment and Service, Postgres as a
  StatefulSet and Service. The chart reads the API's image from `images.api`.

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

## Install

Build the image and push it where the cluster can pull it, then install the chart:

```sh
docker build -t registry.example.com/acme/api:1 src
docker push registry.example.com/acme/api:1
helm install acme ./chart --namespace acme --create-namespace \
  --set images.api=registry.example.com/acme/api:1
kubectl -n acme rollout status deployment/acme-api
```

Try it:

```sh
kubectl -n acme port-forward service/acme-api 8080:80 &
curl -s localhost:8080/healthz
curl -s -X POST localhost:8080/items -d '{"name": "first"}'
curl -s localhost:8080/items
```

## Update

Build a new image and upgrade. Postgres keeps its data and its generated password:

```sh
docker build -t registry.example.com/acme/api:2 src
docker push registry.example.com/acme/api:2
helm upgrade acme ./chart --namespace acme --reuse-values \
  --set images.api=registry.example.com/acme/api:2
kubectl -n acme rollout status deployment/acme-api
```

## Remove

```sh
helm uninstall acme --namespace acme
```

Uninstalling keeps Postgres's volume and the Secret holding its password, so a mistaken
uninstall loses nothing: installing again with the same release name finds both. To remove the
data too:

```sh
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
