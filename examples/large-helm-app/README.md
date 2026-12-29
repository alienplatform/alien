# large-helm-app

Acme's documents product, shipped as one Helm chart into a Kubernetes cluster the customer already
runs: the stand-in for a large enterprise install. A signed-in user adds a document; a model
reads it, says in one sentence what it is about, and makes it searchable.

- `src/`: Acme's five services, in one TypeScript codebase on Node 22. Each service has a named
  Dockerfile target and starts from its own image.
- `model/`: `acme/model`, a small model that runs on CPU, for a try-out with no account and for
  sites with no internet.
- `chart/`: Acme's chart, named `acme`. One namespace, no cluster-scoped objects.

| Workload | What it does |
| --- | --- |
| `web` | The page, behind sign-in through `identity`. Serves Dex under `/dex`, so users only ever open `publicUrl` |
| `api` | `POST /documents`, `GET /documents`, `DELETE /documents/:id`, `GET /search?q=` (vector search), `POST /ask` (the model answers from the closest documents) |
| `worker` | Takes each new document from RabbitMQ, calls the model for its embedding and its one-sentence answer, logs `worker document=<id> ...` |
| `indexer` | Writes the embedding as a pgvector row with the answer; removes deleted documents |
| `scheduler` | Every `scheduler.intervalSeconds` (default 60, at least 10), one run across replicas (a lock in Valkey) sends back to the worker any document the current embedding model has not embedded, and to the indexer any delete that did not finish, at most once every two minutes per document, logs `scheduler run=<n> requeued=<k>` and records the run in the `scheduler_runs` table |
| `identity` | Dex. A test user for the try-out, or connectors to the customer's identity provider |
| `postgres` | Postgres 16 with pgvector. Volume `data-acme-postgres-0` |
| `rabbitmq` | RabbitMQ 4. Volume `data-acme-rabbitmq-0` |
| `valkey` | Valkey 8 (Redis-compatible): sign-in sessions and the scheduler's lock. No volume |
| `model` | Unless `model.url` is set: llama.cpp serving the chat and the embeddings model |

Each service writes one line per request (`method=GET path=/documents status=200 duration_ms=3`),
answers `GET /healthz` with `200` once its dependencies answer and `503` until then, and waits for
its dependencies at start without exiting, so a fresh install has no restarts.

The model is any OpenAI-compatible endpoint. `acme/model` bundles two open models, by checksum:

| Model | Use | Licence |
| --- | --- | --- |
| [Qwen2.5-0.5B-Instruct](https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF), Q4_K_M | Chat | Apache-2.0 |
| [bge-small-en-v1.5](https://huggingface.co/CompendiumLabs/bge-small-en-v1.5-gguf), Q8_0 | Embeddings (384 dimensions) | MIT |

Every image the chart runs, and its licence:

| Image | What | Licence |
| --- | --- | --- |
| `pgvector/pgvector:pg16` | Postgres 16 with pgvector | PostgreSQL License (both) |
| `library/rabbitmq:4-alpine` | RabbitMQ 4 | MPL-2.0 |
| `valkey/valkey:8-alpine` | Valkey 8 | BSD-3-Clause |
| `dexidp/dex:v2.46.0` | Dex | Apache-2.0 |
| `acme/{api,web,worker,indexer,scheduler}` | Acme's services, on `node:22-alpine` | Node.js: MIT; `pg`, `amqplib`, `ioredis`: MIT |
| `acme/model` | On `ggml-org/llama.cpp:server-b13119`, with the two models above | llama.cpp: MIT |

## Tests

The services' tests run against real Postgres with pgvector, RabbitMQ, Valkey and Dex in Docker,
with a small OpenAI-compatible stub as the model:

```sh
(cd src && npm ci && npm test)
```

The chart's checks render it with every setting below and check each workload (needs `helm`):

```sh
(cd src && npm ci) && ./test-chart.sh
```

## Release with Alien

Not released yet: the `alien` CLI that does this replaces today's `alien`, whose `alien init`
starts a new project from a template instead. This section describes it ahead of that release.

Registration runs at Helm hook weight `-80` and creates the pull Secret. Pre-install hooks
that need it must have a weight greater than `-80`. Acme's migration uses the default weight `0`.

Start in a clean copy of this folder in its own Git repository. Use Bash, Docker with Buildx,
Helm 3, kubectl, jq and the Alien CLI that supports Helm releases. The cluster needs a default
StorageClass. For a plain Helm install instead, skip to [Install with Helm](#install-with-helm).

Sign in outside the project and approve the code in your browser. Then prepare the project.
`alien.yaml` already lists all six builds, the four images to copy and the values file.
`alien prepare` makes the project's signing keys outside the repository and writes their root key
ID in place of the example one, adds the operator dependency and pull secret, removes the archive
exclusion from `chart/.helmignore`, and leaves those changes for you to read and commit before
releasing. `alien check` then says that `alien.yaml` and the chart agree.

```sh
(cd .. && alien login)
alien prepare
alien check
git add -A
git diff --cached --stat
git commit --quiet -m "Add Alien"
alien release --json
alien links create --group Acme
```

Run the printed Helm install command on the target cluster and wait for the scheduler to start.
Keep the enrollment code private.
Set `NAMESPACE` to the namespace from that command. For a private CA, add
`--set-file global.caBundle="$CA_FILE"` to the install command.

```sh
kubectl -n "$NAMESPACE" get pods
kubectl -n "$NAMESPACE" wait --for=condition=complete job -l acme.example/batch=acme-1 --timeout=120s
kubectl -n "$NAMESPACE" get events --field-selector involvedObject.kind=Pod,reason=Pulled | grep acme-batch-1-
helm -n "$NAMESPACE" history acme
helm -n "$NAMESPACE" get values acme -a -o json | jq -e '.images.postgres.tag == "pg16"'
```

Wait for Healthy in the dashboard. Check the running web service, then change its health response
and publish a second release. The operator applies it automatically.

```sh
health="/api/v1/namespaces/$NAMESPACE/services/acme-web:http/proxy/healthz"
kubectl get --raw "$health" | grep -x ok
sed -i.bak 's/send(res, 200, "ok")/send(res, 200, "ok updated")/' src/lib/service.ts
rm src/lib/service.ts.bak
git add src/lib/service.ts
git commit -m "Show the new release in the health response"
alien release --json
```

Wait for the new release to show Healthy, then check the same endpoint again.

```sh
kubectl get --raw "$health" | grep -x 'ok updated'
helm -n "$NAMESPACE" history acme
kubectl -n "$NAMESPACE" get configmap acme-release -o jsonpath='{.data.revision}{"\n"}'
kubectl -n "$NAMESPACE" get events --field-selector involvedObject.kind=Job,reason=Completed
kubectl -n "$NAMESPACE" wait --for=condition=complete job -l acme.example/batch=acme-2 --timeout=120s
kubectl -n "$NAMESPACE" get events --field-selector involvedObject.kind=Pod,reason=Pulled | grep acme-batch-2-
kubectl -n "$NAMESPACE" get pods
```

Expect revision 2 and one successful migration Job per revision.

### Publish the same commit again

Alien assigns a new chart version to each release. This chart puts that version on every long-running
workload’s pod template, so even the same commit rolls all ten workloads. The five Node services also use a
new bootstrap Secret for each revision. Expect a brief interruption while the databases restart.
The [smaller chart](../helm-chart/README.md#add-alien) shows how to check an unchanged
release that keeps its pods.

```sh
git status --short
alien release --json
```

Wait for revision 3 to be deployed and the dashboard to show Healthy on the newest release.
Check that the web response is unchanged and each revision has one completed migration.

```sh
helm -n "$NAMESPACE" history acme
kubectl get --raw "$health" | grep -x 'ok updated'
kubectl -n "$NAMESPACE" get events --field-selector involvedObject.kind=Job,reason=Completed
kubectl -n "$NAMESPACE" wait --for=condition=complete job -l acme.example/batch=acme-3 --timeout=120s
kubectl -n "$NAMESPACE" get pods
```

Continue to [Remove](#remove).

## Install with Helm

Start from the chart before `alien prepare`. Set `REGISTRY` to a registry the cluster can pull from
and `NAMESPACE` to the namespace for this install. Run the following in Bash.

```sh
for name in api web worker indexer scheduler; do
  docker build --target "$name" -t "$REGISTRY/acme/$name:1" src
  docker push "$REGISTRY/acme/$name:1"
done
docker build -t "$REGISTRY/acme/model:1" model
docker push "$REGISTRY/acme/model:1"
```

Each image is its own value, `images.<name>`: `registry`, `repository`, `tag` and `digest`. A
digest pins the image when set, else the tag; an empty tag on Acme's images is the chart's
`appVersion`. Point all six Acme images at your registry:

```sh
images=()
for name in api web worker indexer scheduler model; do
  images+=(--set "images.$name.registry=$REGISTRY" --set "images.$name.tag=1")
done
```

Both Dockerfiles build for `linux/amd64` and `linux/arm64`, as do the four third-party images.

### Try it with the model in the chart

The chart requires `publicUrl`. The supplied `install.yaml` sets it for port forwarding.
For a new namespace, create it and enforce Pod Security `restricted`. Skip the first two
commands when using an existing namespace.

```sh
kubectl create namespace "$NAMESPACE"
kubectl label namespace "$NAMESPACE" pod-security.kubernetes.io/enforce=restricted
helm install acme ./chart --namespace "$NAMESPACE" -f install.yaml \
  "${images[@]}" \
  --wait --timeout 10m
kubectl -n "$NAMESPACE" get pods
kubectl -n "$NAMESPACE" wait --for=condition=complete job -l acme.example/batch=acme-1 --timeout=120s
kubectl -n "$NAMESPACE" get events --field-selector involvedObject.kind=Pod,reason=Pulled | grep acme-batch-1-
```

Sign in as the test user `test@acme.example`. Its password is generated into the Secret
`acme-identity`:

```sh
kubectl -n "$NAMESPACE" get secret acme-identity -o jsonpath='{.data.password}' | base64 -d; echo
kubectl -n "$NAMESPACE" port-forward service/acme-web 8080:80
```

Open <http://localhost:8080>, sign in, and add a document. Within seconds its row shows `ready`
and the model's answer. Search finds it, and Ask answers from it.

### With your own model

Setting `model.url` to any OpenAI-compatible endpoint uses it, and the in-chart model does not run.
The key goes in a Secret:

```sh
kubectl -n "$NAMESPACE" create secret generic acme-model --from-literal=apiKey="$OPENAI_API_KEY"
helm install acme ./chart --namespace "$NAMESPACE" -f install.yaml \
  "${images[@]}" \
  --set model.url=https://api.openai.com/v1 \
  --set model.chatModel=gpt-4o-mini \
  --set model.embeddingModel=text-embedding-3-small \
  --set model.existingSecret=acme-model \
  --wait --timeout 10m
```

`model.embeddingsUrl` sets another address for embeddings, when your provider serves them apart.

## Settings for enterprise clusters

Supply shared settings at install time. Alien reserves these values for the environment admin,
so leave them out of the release.

### A registry mirror: `global.imageRegistry`

It replaces the registry of every image, Acme's and third party; the repository path, tag and
digest stay. Copy these images to the mirror, keeping their paths (`docker buildx imagetools
create` copies an image with its digest):

| Image | Copy to `<mirror>/` |
| --- | --- |
| `docker.io/pgvector/pgvector:pg16@sha256:e6d8e5e37ceb25639628e11ca011b90ff6f2b7beb9c2698b2575f3b0038a4c30` | `pgvector/pgvector:pg16` |
| `docker.io/library/rabbitmq:4-alpine@sha256:c71e1fed771e837b535e8dc6f54f09b6048190b71e85003d02afc07e6542f0df` | `library/rabbitmq:4-alpine` |
| `docker.io/valkey/valkey:8-alpine@sha256:bed06242130285d540e3ab29a3a4128b72a05aeef0753d89320d5c1bd9a3998f` | `valkey/valkey:8-alpine` |
| `ghcr.io/dexidp/dex:v2.46.0@sha256:933fcd3f523338c847b88ef84a7145fb2fcb7b9917f08418612afeaaa2001777` | `dexidp/dex:v2.46.0` |
| `$REGISTRY/acme/{api,web,worker,indexer,scheduler,model}:1` | `acme/<name>:1` |

```sh
MIRROR=mirror.example.com
for image in pgvector/pgvector:pg16@sha256:e6d8e5e37ceb25639628e11ca011b90ff6f2b7beb9c2698b2575f3b0038a4c30 \
  library/rabbitmq:4-alpine@sha256:c71e1fed771e837b535e8dc6f54f09b6048190b71e85003d02afc07e6542f0df \
  valkey/valkey:8-alpine@sha256:bed06242130285d540e3ab29a3a4128b72a05aeef0753d89320d5c1bd9a3998f; do
  docker buildx imagetools create --tag "$MIRROR/${image%@*}" "docker.io/$image"
done
docker buildx imagetools create --tag "$MIRROR/dexidp/dex:v2.46.0" \
  ghcr.io/dexidp/dex:v2.46.0@sha256:933fcd3f523338c847b88ef84a7145fb2fcb7b9917f08418612afeaaa2001777
for name in api web worker indexer scheduler model; do
  docker buildx imagetools create --tag "$MIRROR/acme/$name:1" "$REGISTRY/acme/$name:1"
done
```

and install with `--set global.imageRegistry="$MIRROR"`. To pin Acme's images by digest too, set
`images.<name>.digest` (for example `images.api.digest=sha256:...`).

### A proxy and a private certificate authority: `global.proxy`, `global.caBundle`

```yaml
# enterprise.yaml
global:
  proxy: http://proxy.example.com:3128
  noProxy: .example.com
  caBundle: |
    -----BEGIN CERTIFICATE-----
    ...
    -----END CERTIFICATE-----
```

```sh
helm install acme ./chart --namespace "$NAMESPACE" -f install.yaml -f enterprise.yaml ...
```

Every long-running workload gets `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY` (the chart's own services,
`.svc`, `.cluster.local` and `localhost` are always in it), and the bundle mounted at
`/etc/acme/ca/ca.crt`. Acme's services trust it through `NODE_EXTRA_CA_CERTS` and send their model
calls through the proxy; Dex trusts it through `SSL_CERT_DIR`.

### Labels, annotations, priority and security context

`global.labels` goes on every object and pod, `global.annotations` on every pod, and both on the
two volumes' claims; `global.podSecurityContext` is merged over every pod's security context, and
`global.priorityClassName` names every pod's PriorityClass.
Set the labels and annotations at the first install: Kubernetes refuses a change to a StatefulSet's
volume claims, so changing them later means deleting the two StatefulSets with
`kubectl -n "$NAMESPACE" delete statefulset acme-postgres acme-rabbitmq --cascade=orphan` before the
upgrade (the volumes and their data stay), and relabelling the existing claims with
`kubectl -n "$NAMESPACE" label pvc`.

Every pod runs as non-root with the `RuntimeDefault` seccomp profile, no added capabilities and no
privilege escalation, and every container's root filesystem is read-only (Acme's six images and the
four third-party ones; each writes only to its volume or an `emptyDir`). Acme's images run as uid
1000 (`acme/model`: 65532) and the chart sets no user for them. The third-party images need one:
Postgres 999, RabbitMQ 100, Valkey 999, Dex 1001, with `fsGroup` on the two volumes so the user owns
them, and `fsGroupChangePolicy: OnRootMismatch` so a restart keeps their files' rights: without it,
on storage that applies `fsGroup` (EBS), every start makes the files group-readable, and RabbitMQ
refuses its cookie and Postgres its data folder after the first restart.

### Network policies

`networkPolicy.enabled` (on by default) gives each internal service a NetworkPolicy: each takes connections only
from the chart's pods that use it. The api has no sign-in of its own, so only the web reaches it;
Postgres takes the api, worker, indexer and scheduler; RabbitMQ the api, worker, indexer and scheduler;
Valkey the web and scheduler; the model the api and worker; Dex the web. worker, indexer and
scheduler take none. The web takes connections from anywhere, for the Ingress, the Route or a
port-forward. They are enforced only where the cluster's network plugin enforces NetworkPolicy.

### OpenShift

`--set openshift.enabled=true` sets no user, group or `fsGroup` anywhere: OpenShift's
`restricted-v2` assigns them, including the `fsGroup` that owns the two volumes. Not yet tried on an
OpenShift cluster.
`--set openshift.route.enabled=true` adds a Route to the web, for a cluster without an Ingress
controller.

### Ingress and sign-in

`publicUrl` is the address users open; Dex's issuer and the sign-in redirect are built from it.

```sh
--set publicUrl=https://acme.example.com \
--set ingress.enabled=true --set ingress.className=nginx \
--set ingress.host=acme.example.com --set ingress.tlsSecretName=acme-tls
```

For a real identity provider, turn the test user off and give Dex a connector, as in
[Dex's documentation](https://dexidp.io/docs/connectors/):

```yaml
identity:
  testUser:
    enabled: false
  connectors:
    - type: oidc
      id: corp
      name: Corp
      config:
        issuer: https://login.example.com
        clientID: acme
        clientSecret: $CORP_CLIENT_SECRET
        redirectURI: https://acme.example.com/dex/callback
  extraEnv:
    - name: CORP_CLIENT_SECRET
      valueFrom:
        secretKeyRef:
          name: acme-corp-oidc
          key: clientSecret
```

### External Postgres, RabbitMQ and Valkey

Each in-chart one is replaced by setting its `external.host` and `existingSecret` (a Secret with a
`password` key), for example `postgres.external.host=db.example.com` and
`postgres.existingSecret=acme-db`. `valkey` takes any Redis-protocol server; installs may share
one, since the web and scheduler start every key with `<namespace>/<release>:`. An external
Postgres needs the `vector` extension created in its database once, by an admin:
`create extension vector;`.

## Update with Helm

The pre-install and pre-upgrade Job uses the API image to simulate migration time. It sleeps
for five seconds by default. The services apply the schema under a database lock once Postgres
exists. To exercise a long migration, set `migration.sleepSeconds=605` and choose a Helm timeout
longer than the migration. Successful hooks are deleted. Inspect a failed Job before retrying.

The indexer Deployment and Postgres StatefulSet both have the name `acme-postgres`. Use the kind
as well as the name when inspecting them. Each service has its own ServiceAccount. The bootstrap
Job and scheduler mount API tokens. The bootstrap Job fills a new Secret for the revision. The five
Node services wait for its key. All except web also wait for Postgres.

On startup the scheduler submits a short batch Job. The scheduler can create, get, list
and delete Jobs in this namespace. Use a dedicated namespace because creating Jobs allows
a service to run pods there. The batch pod runs without an API token and pulls the same
image as the scheduler. Kubernetes removes the Job ten minutes after it finishes,
even if you uninstall first.

Each new chart version changes a pod annotation and restarts every workload, including the
databases. Expect a brief interruption and sign in again after Valkey restarts. Documents and
queued messages use persistent storage. To try an update with the same images, package a new
chart version.

```sh
helm package chart --version 0.2.0
helm upgrade acme ./acme-0.2.0.tgz --namespace "$NAMESPACE" --reuse-values --wait --timeout 10m
helm -n "$NAMESPACE" history acme
kubectl -n "$NAMESPACE" get events --field-selector involvedObject.kind=Job,reason=Completed
kubectl -n "$NAMESPACE" wait --for=condition=complete job -l acme.example/batch=acme-2 --timeout=120s
kubectl -n "$NAMESPACE" get events --field-selector involvedObject.kind=Pod,reason=Pulled | grep acme-batch-2-
```

## Remove

```sh
helm uninstall acme --namespace "$NAMESPACE" --wait
```

Helm leaves failed hook Jobs behind. If the first install failed during migration, inspect
the Job and its events before removing it. For revision 1, run the following after uninstall.

```sh
kubectl -n "$NAMESPACE" delete job acme-migrate-1
```

Helm can stop the operator before all application pods have exited. Completed batch Jobs
and their pods remain until their ten-minute cleanup. With Alien, the app namespace keeps
`acme-pull`. The operator namespace keeps its ServiceAccount and the identity, launch, state
and pull Secrets for reinstall.

With either install method, the default settings leave the app namespace
with two PersistentVolumeClaims, `data-acme-postgres-0` (documents and their
embeddings) and `data-acme-rabbitmq-0` (messages not yet processed), and the four generated Secrets
`acme-postgres`, `acme-rabbitmq`, `acme-valkey` (their passwords) and `acme-identity` (the test
user's password and the web's client secret). Valkey and the model keep no volume: sessions are
lost, and the models are inside `acme/model`. Reinstall with the same release name to reuse the
claims and passwords.

To erase just the app data and passwords after uninstall, delete the four Secrets and both claims.

```sh
kubectl -n "$NAMESPACE" delete secret acme-postgres acme-rabbitmq acme-valkey acme-identity
kubectl -n "$NAMESPACE" delete pvc data-acme-postgres-0 data-acme-rabbitmq-0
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

```sh
OPERATOR_NAMESPACE="$NAMESPACE-acme-operator"
kubectl -n "$NAMESPACE" get pvc,secret,job,serviceaccount
kubectl -n "$OPERATOR_NAMESPACE" get secret,serviceaccount
policy="$OPERATOR_NAMESPACE-no-token-secrets"
kubectl get validatingadmissionpolicy "$policy" --show-labels
kubectl get validatingadmissionpolicybinding "$policy" --show-labels
```

After confirming the contents, delete the app namespace first.

```sh
kubectl delete namespace "$NAMESPACE"
kubectl delete namespace "$OPERATOR_NAMESPACE"
```

Only after both namespaces are gone, have the cluster admin remove the binding and policy
if they belong exclusively to this install.

```sh
kubectl delete validatingadmissionpolicybinding "$policy"
kubectl delete validatingadmissionpolicy "$policy"
```

## Argo CD and other renderers

The chart generates its passwords once and reads them back from the cluster on every
`helm upgrade`. A tool that renders with `helm template`, such as Argo CD, cannot read them back and
would generate new ones on every sync, which breaks sign-in and, after a restart, the services'
connections. There, create the Secrets once and point the chart at them:

```sh
for name in postgres rabbitmq valkey; do
  kubectl -n "$NAMESPACE" create secret generic "acme-$name-password" \
    --from-literal=password="$(openssl rand -hex 24)"
done
password=$(openssl rand -hex 12)
kubectl -n "$NAMESPACE" create secret generic acme-identity-own \
  --from-literal=clientSecret="$(openssl rand -hex 24)" \
  --from-literal=password="$password" \
  --from-literal=hash="$(htpasswd -nbBC 10 '' "$password" | cut -d: -f2)"
```

and set `postgres.existingSecret=acme-postgres-password`, `rabbitmq.existingSecret=acme-rabbitmq-password`,
`valkey.existingSecret=acme-valkey-password` and `identity.existingSecret=acme-identity-own`. The chart then uses your passwords. The bootstrap Job still populates its own key.
