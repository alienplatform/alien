// Renders the chart with `helm template` and checks what the README and the enterprise settings
// promise for every workload. Run by ../test-chart.sh; needs helm.
import assert from "node:assert/strict"
import { execFileSync } from "node:child_process"
import { test } from "node:test"
import { parseAllDocuments } from "yaml"

const CHART = new URL("../chart", import.meta.url).pathname
const BASE = ["--set", "images.registry=registry.example.com", "--set", "images.tag=1"]
const OURS = ["api", "web", "worker", "indexer", "scheduler", "model"]

type K8s = any

function render(...args: string[]): K8s[] {
  const out = execFileSync("helm", ["template", "acme", CHART, ...args], { encoding: "utf8" })
  return parseAllDocuments(out)
    .map(d => d.toJS())
    .filter(Boolean)
}

function renderFails(...args: string[]): string {
  try {
    execFileSync("helm", ["template", "acme", CHART, ...args], { encoding: "utf8", stdio: "pipe" })
  } catch (error) {
    return String((error as { stderr: string }).stderr)
  }
  throw new Error(`rendered with ${args.join(" ")}`)
}

const workloads = (objects: K8s[]) =>
  objects.filter(o => ["Deployment", "StatefulSet"].includes(o.kind))
const containers = (w: K8s): K8s[] => w.spec.template.spec.containers

test("renders with the in-chart model, and refuses to render without images or a model", () => {
  const objects = render(...BASE, "--set", "localModel.enabled=true")
  assert.deepEqual(
    workloads(objects)
      .map(w => w.metadata.name)
      .sort(),
    [
      "acme-api",
      "acme-identity",
      "acme-indexer",
      "acme-model",
      "acme-postgres",
      "acme-rabbitmq",
      "acme-redis",
      "acme-scheduler",
      "acme-web",
      "acme-worker",
    ],
  )
  assert.match(renderFails("--set", "localModel.enabled=true"), /images.registry/)
  assert.match(
    renderFails("--set", "localModel.enabled=true", "--set", "images.registry=r"),
    /images.tag/,
  )
  assert.match(renderFails(...BASE), /model.url must be set, or localModel.enabled=true/)
})

test("no cluster-scoped objects", () => {
  const kinds = new Set(render(...BASE, "--set", "localModel.enabled=true").map(o => o.kind))
  assert.deepEqual([...kinds].sort(), ["Deployment", "Secret", "Service", "StatefulSet"])
})

test("every pod meets Pod Security restricted, and Acme's containers have read-only roots", () => {
  for (const w of workloads(render(...BASE, "--set", "localModel.enabled=true"))) {
    const pod = w.spec.template.spec
    assert.equal(pod.securityContext.runAsNonRoot, true, w.metadata.name)
    assert.equal(pod.securityContext.seccompProfile.type, "RuntimeDefault", w.metadata.name)
    assert.deepEqual(pod.imagePullSecrets, undefined, w.metadata.name)
    for (const c of containers(w)) {
      assert.equal(c.securityContext.allowPrivilegeEscalation, false, c.name)
      assert.deepEqual(c.securityContext.capabilities, { drop: ["ALL"] }, c.name)
      assert.equal(c.securityContext.readOnlyRootFilesystem, true, c.name)
      assert.ok(c.readinessProbe, `${c.name} has a readiness probe`)
      assert.ok(c.resources.requests.cpu && c.resources.requests.memory, c.name)
    }
    const component = w.metadata.labels["app.kubernetes.io/component"]
    if (OURS.includes(component)) {
      assert.equal(pod.securityContext.runAsUser, undefined, `${component}: the image's user`)
    }
  }
})

test("openshift.enabled leaves every pod's user and group to the cluster", () => {
  const objects = render(
    ...BASE,
    "--set",
    "localModel.enabled=true",
    "--set",
    "openshift.enabled=true",
  )
  for (const w of workloads(objects)) {
    const sc = w.spec.template.spec.securityContext
    assert.deepEqual(
      [sc.runAsUser, sc.runAsGroup, sc.fsGroup],
      [undefined, undefined, undefined],
      w.metadata.name,
    )
  }
  const route = render(
    ...BASE,
    "--set",
    "localModel.enabled=true",
    "--set",
    "openshift.route.enabled=true",
  ).find(o => o.kind === "Route")
  assert.equal(route.spec.to.name, "acme-web")
})

test("Acme's Deployments roll one new pod at a time and keep the old one until it is ready", () => {
  for (const w of workloads(render(...BASE, "--set", "localModel.enabled=true"))) {
    const component = w.metadata.labels["app.kubernetes.io/component"]
    if (!OURS.includes(component)) continue
    assert.deepEqual(w.spec.strategy.rollingUpdate, { maxSurge: 1, maxUnavailable: 0 }, component)
  }
})

test("global settings reach every workload and every container", () => {
  const ca = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n"
  const objects = render(
    ...BASE,
    "--set",
    "localModel.enabled=true",
    "--set",
    "global.imageRegistry=mirror.example.com:5000",
    "--set",
    "global.proxy.http=http://proxy:3128",
    "--set",
    "global.proxy.https=http://proxy:3128",
    "--set",
    "global.proxy.noProxy=.corp",
    "--set-string",
    `global.caBundle=${ca}`,
    "--set",
    "global.labels.team=docs",
    "--set",
    "global.annotations.owner=platform",
    "--set",
    "global.podSecurityContext.fsGroupChangePolicy=OnRootMismatch",
    "--set",
    "imagePullSecrets[0].name=acme-pull",
  )
  const images: string[] = []
  for (const o of objects)
    assert.equal(o.metadata.labels.team, "docs", `${o.kind} ${o.metadata.name}`)
  for (const w of workloads(objects)) {
    const pod = w.spec.template.spec
    assert.equal(w.spec.template.metadata.labels.team, "docs", w.metadata.name)
    assert.equal(w.spec.template.metadata.annotations.owner, "platform", w.metadata.name)
    assert.equal(pod.securityContext.fsGroupChangePolicy, "OnRootMismatch", w.metadata.name)
    assert.deepEqual(pod.imagePullSecrets, [{ name: "acme-pull" }], w.metadata.name)
    assert.ok(
      pod.volumes.some((v: K8s) => v.configMap?.name === "acme-ca-bundle"),
      w.metadata.name,
    )
    for (const c of containers(w)) {
      images.push(c.image)
      const env = Object.fromEntries(c.env.map((e: K8s) => [e.name, e.value]))
      assert.equal(env.HTTPS_PROXY, "http://proxy:3128", c.name)
      assert.equal(env.HTTP_PROXY, "http://proxy:3128", c.name)
      assert.match(
        env.NO_PROXY,
        /^localhost,127\.0\.0\.1,\.svc,\.cluster\.local,acme-api,.*,\.corp$/,
        c.name,
      )
      assert.equal(env.NODE_USE_ENV_PROXY, "1", c.name)
      assert.equal(env.NODE_EXTRA_CA_CERTS, "/etc/acme/ca/ca.crt", c.name)
      assert.ok(
        c.volumeMounts.some((m: K8s) => m.mountPath === "/etc/acme/ca"),
        c.name,
      )
    }
  }
  assert.equal(images.length, 11)
  for (const image of images) assert.match(image, /^mirror\.example\.com:5000\//)
  // Third-party images keep their repository path, tag and digest.
  assert.ok(
    images.includes(
      "mirror.example.com:5000/library/redis:7-alpine@sha256:7f7d30b7fdd09467bac58198a1f166dd69789d348d4fe859cccb20e0cf287fbe",
    ),
  )
  assert.equal(objects.find(o => o.kind === "ConfigMap").data["ca.crt"], ca)
})

test("images by digest: a digest set for one of Acme's images pins it", () => {
  const digest = `sha256:${"a".repeat(64)}`
  const objects = render(
    ...BASE,
    "--set",
    "localModel.enabled=true",
    "--set",
    `images.digests.api=${digest}`,
  )
  const api = workloads(objects).find(w => w.metadata.name === "acme-api")
  assert.equal(containers(api)[0].image, `registry.example.com/acme/api:1@${digest}`)
})

test("generated Secrets are kept on uninstall; existingSecret replaces each", () => {
  const generated = render(...BASE, "--set", "localModel.enabled=true").filter(
    o => o.kind === "Secret",
  )
  const kept = generated.filter(s => s.metadata.annotations?.["helm.sh/resource-policy"] === "keep")
  assert.deepEqual(kept.map(s => s.metadata.name).sort(), [
    "acme-identity",
    "acme-postgres",
    "acme-rabbitmq",
    "acme-redis",
  ])
  const identity = kept.find(s => s.metadata.name === "acme-identity")
  assert.deepEqual(Object.keys(identity.data).sort(), ["clientSecret", "hash", "password"])

  const own = render(
    ...BASE,
    "--set",
    "localModel.enabled=true",
    "--set",
    "postgres.existingSecret=pg",
    "--set",
    "rabbitmq.existingSecret=mq",
    "--set",
    "redis.existingSecret=rd",
    "--set",
    "identity.existingSecret=id",
  )
  assert.deepEqual(
    own.filter(o => o.kind === "Secret").map(s => s.metadata.name),
    ["acme-identity-config"],
  )
  const refs = new Set<string>()
  for (const w of workloads(own))
    for (const c of containers(w))
      for (const e of c.env) if (e.valueFrom?.secretKeyRef) refs.add(e.valueFrom.secretKeyRef.name)
  assert.deepEqual([...refs].sort(), ["id", "mq", "pg", "rd"])
})

test("external Postgres, RabbitMQ, Redis and model replace the in-chart ones", () => {
  const objects = render(
    ...BASE,
    "--set",
    "postgres.external.host=db.example.com",
    "--set",
    "postgres.existingSecret=pg",
    "--set",
    "rabbitmq.external.host=mq.example.com",
    "--set",
    "rabbitmq.existingSecret=mq",
    "--set",
    "redis.external.host=cache.example.com",
    "--set",
    "redis.existingSecret=rd",
    "--set",
    "model.url=https://models.example.com/v1",
    "--set",
    "model.existingSecret=model-key",
  )
  assert.deepEqual(
    workloads(objects)
      .map(w => w.metadata.name)
      .sort(),
    ["acme-api", "acme-identity", "acme-indexer", "acme-scheduler", "acme-web", "acme-worker"],
  )
  const api = containers(workloads(objects).find(w => w.metadata.name === "acme-api"))[0]
  const env = Object.fromEntries(
    api.env.map((e: K8s) => [e.name, e.value ?? e.valueFrom.secretKeyRef.name]),
  )
  assert.equal(env.PGHOST, "db.example.com")
  assert.equal(env.RABBITMQ_HOST, "mq.example.com")
  assert.equal(env.MODEL_URL, "https://models.example.com/v1")
  assert.equal(env.MODEL_API_KEY, "model-key")
  assert.match(
    renderFails(...BASE, "--set", "model.url=u", "--set", "postgres.external.host=db"),
    /postgres.existingSecret must name the Secret/,
  )
})

test("Ingress routes the public address to the web", () => {
  const ingress = render(
    ...BASE,
    "--set",
    "localModel.enabled=true",
    "--set",
    "ingress.enabled=true",
    "--set",
    "ingress.className=nginx",
    "--set",
    "ingress.host=acme.example.com",
    "--set",
    "ingress.tlsSecretName=acme-tls",
  ).find(o => o.kind === "Ingress")
  assert.equal(ingress.spec.ingressClassName, "nginx")
  assert.deepEqual(ingress.spec.tls, [{ hosts: ["acme.example.com"], secretName: "acme-tls" }])
  assert.equal(ingress.spec.rules[0].http.paths[0].backend.service.name, "acme-web")
})
