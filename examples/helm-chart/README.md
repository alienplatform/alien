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

The commit needs a name and email in git. If git has none yet, set them first:

```sh
git config --global user.name "Your Name"
git config --global user.email "you@example.com"
```

<!-- verify -->
```sh
git clone --quiet --depth 1 --branch v2 https://github.com/alienplatform/alien.git alien-examples
cp -R alien-examples/examples/helm-chart acme
cd acme
git init --quiet && git add -A && git commit --quiet -m "Acme's product"
```

## Install

For automatic updates, skip to [Add Alien](#add-alien) from a clean copy instead.

You need `docker`, `helm`, `kubectl` and a cluster. `registry.example.com` stands for a registry
your cluster can pull from: use yours.

Build the API's image, push it and install the chart:

<!-- verify -->
```sh
docker build -t registry.example.com/acme-helm/api:1 api
docker push registry.example.com/acme-helm/api:1
helm install acme ./chart --namespace acme --create-namespace \
  --set images.api=registry.example.com/acme-helm/api:1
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

For the plain Helm install, build a new image and upgrade. Postgres keeps its data and its generated password:

<!-- verify -->
```sh
docker build -t registry.example.com/acme-helm/api:2 api
docker push registry.example.com/acme-helm/api:2
helm upgrade acme ./chart --namespace acme --reuse-values \
  --set images.api=registry.example.com/acme-helm/api:2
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

Install the Alien CLI:

```sh
curl -fsSL https://app.alien.dev/cli | sh
```

Start from the clean repository in [Get it](#get-it). You need Docker with Buildx, the Alien
CLI, Bash, Helm 3, kubectl and a cluster with a default StorageClass. From outside the
project directory, sign in and approve the code in your browser.

<!-- verify -->
```sh
alien login
```

Return to the project directory. `alien init` writes and commits `alien.yaml`, the operator
dependency and the pull Secret; review the commit before releasing.

<!-- verify -->
```sh
alien init --non-interactive
git show --stat
cat alien.yaml
```

### Publish and install with Alien

<!-- verify -->
```sh
alien release --json
alien links create --group Acme
```

Run the printed Helm install command on your cluster. Keep the enrollment code private.
Set `NAMESPACE` to the namespace from that command. For a private CA, add
`--set-file global.caBundle="$CA_FILE"` to the install command.

Wait for Healthy in the dashboard. Check the running API, then change its health response
and publish a second release. The operator applies it automatically.

<!-- verify -->
```sh
health="/api/v1/namespaces/$NAMESPACE/services/acme-api:http/proxy/healthz"
kubectl get --raw "$health" | grep -x ok
sed -i.bak 's/send(res, 200, "ok")/send(res, 200, "ok updated")/' api/server.ts
rm api/server.ts.bak
sed -i.bak 's/await res.text(), "ok"/await res.text(), "ok updated"/' api/server.test.ts
rm api/server.test.ts.bak
git add api/server.ts api/server.test.ts
git commit -m "Show the new release in the health response"
alien release --json
```

Wait for the new release to show Healthy, then check the same endpoint again.

<!-- verify -->
```sh
kubectl get --raw "$health" | grep -x 'ok updated'
helm -n "$NAMESPACE" history acme
```

Publish once more with the same files. Save the pod identities and restart counts first.

<!-- verify -->
```sh
workloads() {
  kubectl -n "$NAMESPACE" get pods -l app.kubernetes.io/instance=acme \
    -o custom-columns=NAME:.metadata.name,UID:.metadata.uid,RESTARTS:'.status.containerStatuses[*].restartCount' \
    --sort-by=.metadata.name
}
before=$(workloads)
alien release --json
```

Wait for revision 3 to be deployed and the dashboard to show Healthy on the newest release.
The API and Postgres pods should be unchanged. Expect no output from `diff` in Bash.

<!-- verify -->
```sh
helm -n "$NAMESPACE" history acme
after=$(workloads)
diff -u <(echo "$before") <(echo "$after")
```

Remove the install. Helm can stop the operator before the API pod exits.
The database claim and password remain in the app namespace, and the operator namespace
keeps its ServiceAccount. `helm uninstall` removes the operator's identity, state and pull
Secrets. To install again, create a new setup link: the old link's enrollment code is already
used.

<!-- verify -->
```sh
helm uninstall acme --namespace "$NAMESPACE" --wait
kubectl -n "$NAMESPACE" get pvc,secret
```

### Erase a disposable Alien install

Only do this after uninstall if both namespaces belong exclusively to this example. Check
the namespace names first. With the default install in `$NAMESPACE` (`acme-production`), the
operator runs in `$NAMESPACE-acme-operator`. Adjust the first line below if your operator
namespace differs.
Deleting these namespaces removes the remaining Secrets, ServiceAccounts and claims and
forgets the operator identity. The storage class determines whether the underlying volumes
are deleted. Back up any data you need first. A fresh install after erasure needs a new setup link.

Helm also keeps a cluster-wide ValidatingAdmissionPolicy and its binding. They prevent
ServiceAccounts from creating long-lived token Secrets. Check the names and labels with
your cluster admin before deleting anything.

<!-- verify -->
```sh
OPERATOR_NAMESPACE="$NAMESPACE-acme-operator"
kubectl -n "$NAMESPACE" get pvc,secret,job,serviceaccount
kubectl -n "$OPERATOR_NAMESPACE" get secret,serviceaccount
policy="$OPERATOR_NAMESPACE-no-token-secrets"
kubectl get validatingadmissionpolicy "$policy" --show-labels
kubectl get validatingadmissionpolicybinding "$policy" --show-labels
```

After confirming the contents, delete the app namespace first.

<!-- verify -->
```sh
kubectl delete namespace "$NAMESPACE"
kubectl delete namespace "$OPERATOR_NAMESPACE"
```

Only after both namespaces are gone, have the cluster admin remove the binding and policy
if they belong exclusively to this install.

<!-- verify -->
```sh
kubectl delete validatingadmissionpolicybinding "$policy"
kubectl delete validatingadmissionpolicy "$policy"
```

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
