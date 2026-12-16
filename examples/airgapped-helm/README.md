# airgapped-helm

Acme's documents product, packaged as one Helm chart for a Kubernetes cluster with no internet
access. A signed-in user adds a document; the bundled CPU model reads it, summarizes it in one
sentence, and makes it searchable, with no external model API and no outbound internet access.

Every container and initContainer image (Acme's six images and all four third-party images) is
read from `chart/values.yaml` and declared in `alien.yaml`. `alien release` bundles them all by
digest into a signed release, and `acmectl sync online` / `acmectl sync site` carries that release
across the air gap into the site's local registry.

- `src/`: Acme's five services (`web`, `api`, `worker`, `indexer`, `scheduler`) in one TypeScript
  codebase on Node 22. Each service has its own Dockerfile target and image.
- `model/`: `acme/model`, a small CPU-only model (`llama.cpp` with `Qwen2.5-0.5B-Instruct` and
  `bge-small-en-v1.5`) so the product runs completely offline with no external AI provider.
- `chart/`: Acme's Helm chart, named `acme`. One app namespace, no cluster-scoped objects.

| Workload | What it does |
| --- | --- |
| `web` | The web UI, behind sign-in through `identity`. Serves Dex under `/dex` |
| `api` | `POST /documents`, `GET /documents`, `DELETE /documents/:id`, `GET /search?q=`, `POST /ask` |
| `worker` | Reads new documents from RabbitMQ, calls `model` for embeddings and summary |
| `indexer` | Stores embeddings in pgvector and removes deleted documents |
| `scheduler` | Periodically requeues unembedded documents and submits a short batch Job |
| `identity` | Dex for local sign-in or the site's identity provider |
| `postgres` | Postgres 16 with pgvector (`data-acme-postgres-0`) |
| `rabbitmq` | RabbitMQ 4 (`data-acme-rabbitmq-0`) |
| `valkey` | Valkey 8 for sign-in sessions and the scheduler lock |
| `model` | In-chart `llama.cpp` serving chat and embeddings on CPU |

Every image the chart runs is listed in `alien.yaml` and carried in the offline bundle:

| Image | What | Licence |
| --- | --- | --- |
| `pgvector/pgvector:pg16` | Postgres 16 with pgvector | PostgreSQL License |
| `library/rabbitmq:4-alpine` | RabbitMQ 4 | MPL-2.0 |
| `valkey/valkey:8-alpine` | Valkey 8 | BSD-3-Clause |
| `dexidp/dex:v2.46.0` | Dex | Apache-2.0 |
| `acme/{api,web,worker,indexer,scheduler}` | Acme's services, on `node:22-alpine` | MIT |
| `acme/model` | On `ggml-org/llama.cpp:server-b13119` with Qwen2.5-0.5B-Instruct (Apache-2.0) and bge-small-en-v1.5 (MIT) | MIT |

## Tests

Run the services' tests against real Postgres (with pgvector), RabbitMQ, Valkey and Dex in Docker:

```sh
(cd src && npm ci && npm test)
```

Lint and render the chart across every configuration (needs `helm`):

```sh
(cd src && npm ci) && ./test-chart.sh
```

Validate `alien.yaml` and every image reference in the chart:

```sh
alien check
```

## Prerequisites

- **Connected machine** (vendor / courier): `git`, Docker with Buildx, `alien`, and `acmectl`.
- **Airgapped site**: a Kubernetes cluster with a default StorageClass, a local OCI site registry
  (such as Harbor, Artifactory, or `registry:2`), `helm` 3, `kubectl`, `acmectl`, and
  `docker login` to the site registry.

## Get it

Copy the example into a Git repository of its own:

The commit needs a name and email in git. If git has none yet, set them first:

```sh
git config --global user.name "Your Name"
git config --global user.email "you@example.com"
```

<!-- verify -->
```sh
git clone --quiet --depth 1 --branch v2 https://github.com/alienplatform/alien.git alien-examples
cp -R alien-examples/examples/airgapped-helm acme
cd acme
git init --quiet && git add -A && git commit --quiet -m "Acme's product"
```

## 1. Publish a release (connected)

Install the Alien CLI:

```sh
curl -fsSL https://app.alien.dev/cli | sh
```

Sign in outside the project directory, initialize Alien, and publish the first release.
`alien.yaml` already declares all six built images, all four third-party images, and `install.yaml`.
`alien init` replaces the placeholder root key ID with yours, adds the operator subchart dependency
and pull Secret, and commits the changes.

<!-- verify -->
```sh
(cd .. && alien login)
alien init --non-interactive --values install.yaml
git show --stat
alien check
alien release --json
```

Create an airgapped setup link for the site in the dashboard (or via the manager API) to obtain
the site's single-use setup code and branded `acmectl` binary. Keep the setup code private.

## 2. Download the signed bundle (connected)

On the connected machine, run `acmectl sync online --new-site` and provide the setup code on
standard input. This creates a private site directory holding the courier key and downloads the
signed bundle into `initech-prod/update/`:

<!-- verify -->
```sh
acmectl sync online --new-site initech-prod
```

Carry only `initech-prod/update/` into the airgapped site (for example over removable media or a
one-way transfer). Keep the courier key in `initech-prod/` on the connected machine.

## 3. Install inside the airgapped site

Inside the airgapped site, log in to the local site registry and set your target variables:

```sh
NAMESPACE="acme-app"
OPERATOR_NAMESPACE="$NAMESPACE-acme-operator"
SITE_REGISTRY="https://registry.internal/acme"
docker login registry.internal
```

For a private CA on the site registry, export `SSL_CERT_FILE="/path/to/site-ca.pem"`. If your site
registry requires authentication to pull images, create the `acme-pull` image pull Secret in both
`$NAMESPACE` and `$OPERATOR_NAMESPACE` before installing:

```sh
kubectl create namespace "$NAMESPACE"
kubectl create namespace "$OPERATOR_NAMESPACE"
kubectl -n "$NAMESPACE" create secret generic acme-pull \
  --type=kubernetes.io/dockerconfigjson \
  --from-file=.dockerconfigjson="$HOME/.docker/config.json"
kubectl -n "$OPERATOR_NAMESPACE" create secret generic acme-pull \
  --type=kubernetes.io/dockerconfigjson \
  --from-file=.dockerconfigjson="$HOME/.docker/config.json"
```

A site registry without login needs none of this: the `helm install` that `acmectl` prints
creates both namespaces, and the operator runs in `$OPERATOR_NAMESPACE`, the namespace passed to
`acmectl sync site --namespace`.

### Load the site registry and install the chart

As a cluster admin, run `acmectl sync site --registry-only`. It verifies every file and signature,
pushes all ten images, the operator images, the chart, and the signed release artifact to
`$SITE_REGISTRY`, writes an install values file, and prints the exact `helm install` command:

<!-- verify -->
```sh
acmectl sync site update \
  --namespace "$OPERATOR_NAMESPACE" \
  --registry "$SITE_REGISTRY" \
  --registry-only
```

Run the printed `helm install` command. It installs Acme's chart in `$NAMESPACE` and the operator
in `$OPERATOR_NAMESPACE`, creating the `acme-operator-courier` Role and the operator's state
Secrets.

### Hand the approved release to the operator

Run `acmectl sync site` (without `--registry-only`). Routine syncs run under the narrow
`acme-operator-courier` Role in `$OPERATOR_NAMESPACE`:

<!-- verify -->
```sh
acmectl sync site update \
  --namespace "$OPERATOR_NAMESPACE" \
  --registry "$SITE_REGISTRY"
```

### Verify the running install

Check that the running install is signed by Acme and healthy, then check the pods and web health
endpoint:

<!-- verify -->
```sh
acmectl verify --namespace "$NAMESPACE"
kubectl -n "$NAMESPACE" get pods
health="/api/v1/namespaces/$NAMESPACE/services/acme-web:http/proxy/healthz"
kubectl get --raw "$health" | grep -x ok
```

### Open and sign in

Sign in as the test user `test@acme.example`. Its password is generated into the Secret
`acme-identity`:

```sh
kubectl -n "$NAMESPACE" get secret acme-identity -o jsonpath='{.data.password}' | base64 -d; echo
kubectl -n "$NAMESPACE" port-forward svc/acme-web 8080:80
```

Open <http://localhost:8080>, sign in with `test@acme.example` and the password above, and add a
document. Within seconds its row shows `ready` and the local model's summary.

## 4. Update offline

On the connected machine, change the health response, commit, and publish a second release:

<!-- verify -->
```sh
sed -i.bak 's/send(res, 200, "ok")/send(res, 200, "ok updated")/' src/lib/service.ts
rm src/lib/service.ts.bak
git add src/lib/service.ts
git commit -m "Show the new release in the health response"
alien release --json
```

Each `acmectl sync site update` without `--registry-only` writes the operator's signed status
report to `update/report.json` in the folder it reads. If site policy permits, copy that file back
into `initech-prod/update/report.json` on the connected machine so `acmectl sync online` uploads
the signed status receipt and downloads only the layers that changed:

<!-- verify -->
```sh
(cd initech-prod && acmectl sync online)
```

Carry the updated `initech-prod/update/` folder into the airgapped site. Preview the changes first
without writing to the registry or cluster, then apply:

<!-- verify -->
```sh
acmectl sync site update \
  --namespace "$OPERATOR_NAMESPACE" \
  --registry "$SITE_REGISTRY" \
  --dry-run

acmectl sync site update \
  --namespace "$OPERATOR_NAMESPACE" \
  --registry "$SITE_REGISTRY"
```

Wait for the rollout to complete, then verify the updated release and confirm only changed layers
were pushed and the new health response is live:

<!-- verify -->
```sh
acmectl verify --namespace "$NAMESPACE"
helm -n "$NAMESPACE" history acme
kubectl get --raw "$health" | grep -x 'ok updated'
```

## Remove

Uninstall the Helm release:

<!-- verify -->
```sh
helm uninstall acme --namespace "$NAMESPACE" --wait
```

Default settings preserve the two PersistentVolumeClaims (`data-acme-postgres-0` and
`data-acme-rabbitmq-0`), the generated Secrets (`acme-postgres`, `acme-rabbitmq`, `acme-valkey`,
`acme-identity`), and the operator namespace with its ServiceAccount, so a reinstall can reuse
the data. `helm uninstall` removes the operator's identity, state and pull Secrets. To install
again, create a new setup link: the old link's enrollment code is already used.

### Erase a disposable install

Only do this after uninstall if both namespaces belong exclusively to this example. Check the
namespace names and contents first:

<!-- verify -->
```sh
OPERATOR_NAMESPACE="$NAMESPACE-acme-operator"
kubectl -n "$NAMESPACE" get pvc,secret,job,serviceaccount
kubectl -n "$OPERATOR_NAMESPACE" get secret,serviceaccount
policy="$OPERATOR_NAMESPACE-no-token-secrets"
kubectl get validatingadmissionpolicy "$policy" --show-labels
kubectl get validatingadmissionpolicybinding "$policy" --show-labels
```

After confirming the contents, delete the app namespace first, then the operator namespace:

<!-- verify -->
```sh
kubectl delete namespace "$NAMESPACE"
kubectl delete namespace "$OPERATOR_NAMESPACE"
```

Only after both namespaces are gone, remove the cluster-wide binding and policy if they belong
exclusively to this install:

<!-- verify -->
```sh
kubectl delete validatingadmissionpolicybinding "$policy"
kubectl delete validatingadmissionpolicy "$policy"
```
