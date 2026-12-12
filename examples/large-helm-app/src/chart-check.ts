// Renders the chart with `helm template` and checks what the README and the enterprise settings
// promise for every workload. Run by ../test-chart.sh; needs helm.
import assert from "node:assert/strict"
import { execFileSync } from "node:child_process"
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import { parseAllDocuments } from "yaml"

const CHART = new URL("../chart", import.meta.url).pathname
const OURS = ["api", "web", "worker", "indexer", "scheduler", "model"]
const BASE = OURS.flatMap(name => [
  "--set",
  `images.${name}.registry=registry.example.com`,
  "--set",
  `images.${name}.tag=1`,
])

type K8s = any

function render(...args: string[]): K8s[] {
  return renderChart(CHART, ...args)
}

function renderChart(chart: string, ...args: string[]): K8s[] {
  const out = execFileSync("helm", ["template", "acme", chart, ...args], { encoding: "utf8" })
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

// Every kind that runs pods; a CronJob's pod template is one level deeper.
const workloads = (objects: K8s[]) =>
  objects.filter(o => ["Deployment", "StatefulSet", "Job", "CronJob"].includes(o.kind))
const template = (w: K8s): K8s =>
  w.kind === "CronJob" ? w.spec.jobTemplate.spec.template : w.spec.template
const containers = (w: K8s): K8s[] => template(w).spec.containers

test("renders with the in-chart model, and refuses to render without a model", () => {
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
      "acme-scheduler",
      "acme-valkey",
      "acme-web",
      "acme-worker",
    ],
  )
  assert.match(renderFails(...BASE), /model.url must be set, or localModel.enabled=true/)
})

test("no cluster-scoped objects", () => {
  const kinds = new Set(render(...BASE, "--set", "localModel.enabled=true").map(o => o.kind))
  assert.deepEqual([...kinds].sort(), [
    "Deployment",
    "NetworkPolicy",
    "Secret",
    "Service",
    "StatefulSet",
  ])
})

test("every pod meets Pod Security restricted, and Acme's containers have read-only roots", () => {
  for (const w of workloads(render(...BASE, "--set", "localModel.enabled=true"))) {
    const pod = template(w).spec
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
    const sc = template(w).spec.securityContext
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
  const claims = workloads(objects).flatMap(w =>
    (w.spec.volumeClaimTemplates ?? []).map((c: K8s) => [w.metadata.name, c.metadata]),
  )
  assert.deepEqual(
    claims.map(([name]) => name),
    ["acme-postgres", "acme-rabbitmq"],
  )
  for (const [name, claim] of claims) {
    assert.equal(claim.labels.team, "docs", `${name}'s claim`)
    assert.equal(claim.annotations.owner, "platform", `${name}'s claim`)
    // A label that changes with the chart's version would make every upgrade of it refused.
    assert.equal(claim.labels["helm.sh/chart"], undefined, `${name}'s claim`)
  }
  for (const w of workloads(objects)) {
    const pod = template(w).spec
    assert.equal(template(w).metadata.labels.team, "docs", w.metadata.name)
    assert.equal(template(w).metadata.annotations.owner, "platform", w.metadata.name)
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
  // Every image keeps its repository path and its digest or tag.
  assert.ok(
    images.includes(
      "mirror.example.com:5000/valkey/valkey@sha256:bed06242130285d540e3ab29a3a4128b72a05aeef0753d89320d5c1bd9a3998f",
    ),
  )
  assert.ok(images.includes("mirror.example.com:5000/acme/api:1"))
  assert.equal(objects.find(o => o.kind === "ConfigMap").data["ca.crt"], ca)
})

test("each image is set on its own: a digest pins it, else the tag, else Acme's appVersion", () => {
  const digest = `sha256:${"a".repeat(64)}`
  const image = (objects: K8s[], name: string) =>
    containers(workloads(objects).find(w => w.metadata.name === name))[0].image
  const objects = render(
    "--set",
    "localModel.enabled=true",
    "--set",
    "images.api.registry=r.example.com",
    "--set",
    "images.api.repository=team/api",
    "--set",
    "images.api.tag=7",
    "--set",
    `images.api.digest=${digest}`,
    "--set",
    "images.web.tag=7",
    "--set",
    "images.postgres.digest=",
  )
  const appVersion = execFileSync("helm", ["show", "chart", CHART], { encoding: "utf8" }).match(
    /^appVersion: "?([^"\n]+)"?$/m,
  )?.[1]
  assert.equal(image(objects, "acme-api"), `r.example.com/team/api@${digest}`)
  assert.equal(image(objects, "acme-web"), "acme/web:7")
  assert.equal(image(objects, "acme-worker"), `acme/worker:${appVersion}`)
  assert.equal(image(objects, "acme-postgres"), "docker.io/pgvector/pgvector:pg16")
  assert.match(
    renderFails(
      ...BASE,
      "--set",
      "localModel.enabled=true",
      "--set",
      "images.valkey.digest=",
      "--set",
      "images.valkey.tag=",
    ),
    /images.valkey.tag or images.valkey.digest must be set/,
  )
})

test("global.priorityClassName reaches every workload's pods", () => {
  for (const w of workloads(render(...BASE, "--set", "localModel.enabled=true")))
    assert.equal(template(w).spec.priorityClassName, undefined, w.metadata.name)
  const objects = render(
    ...BASE,
    "--set",
    "localModel.enabled=true",
    "--set",
    "global.priorityClassName=acme-high",
  )
  assert.equal(workloads(objects).length, 10)
  for (const w of workloads(objects))
    assert.equal(template(w).spec.priorityClassName, "acme-high", w.metadata.name)
})

test("two renders of the same release are the same, but for the generated Secrets' values", () => {
  // Helm's lookup reads the generated Secrets back in a cluster; `helm template` cannot, so their
  // values are new each time. Nothing else may change: no revision, install or upgrade flag, time.
  const args = [...BASE, "--set", "localModel.enabled=true"]
  const strip = (objects: K8s[]) =>
    objects.map(o =>
      o.kind === "Secret" && o.metadata.annotations?.["helm.sh/resource-policy"] === "keep"
        ? { ...o, data: Object.keys(o.data) }
        : o,
    )
  assert.deepEqual(strip(render(...args)), strip(render(...args)))
  const own = [
    ...args,
    ...["postgres", "rabbitmq", "valkey", "identity"].flatMap(c => [
      "--set",
      `${c}.existingSecret=x`,
    ]),
  ]
  const out = (extra: string[]) =>
    execFileSync("helm", ["template", "acme", CHART, ...own, ...extra], { encoding: "utf8" })
  assert.equal(out([]), out(["--is-upgrade"]))
  for (const file of readdirSync(join(CHART, "templates"))) {
    const text = readFileSync(join(CHART, "templates", file), "utf8")
    assert.doesNotMatch(
      text,
      /\.Release\.(Revision|IsInstall|IsUpgrade)|\b(now|date|dateInZone|unixEpoch)\b/,
      file,
    )
  }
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
    "acme-valkey",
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
    "valkey.existingSecret=rd",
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

test("external Postgres, RabbitMQ, Valkey and model replace the in-chart ones", () => {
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
    "valkey.external.host=cache.example.com",
    "--set",
    "valkey.existingSecret=rd",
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

test("web and scheduler prefix their Valkey keys with the namespace and release", () => {
  const objects = render(...BASE, "--namespace", "team-a", "--set", "model.url=u")
  const prefixes = workloads(objects).flatMap(w =>
    containers(w).flatMap(c =>
      (c.env ?? [])
        .filter((e: K8s) => e.name === "VALKEY_KEY_PREFIX")
        .map((e: K8s) => [w.metadata.name, e.value]),
    ),
  )
  assert.deepEqual(prefixes.sort(), [
    ["acme-scheduler", "team-a/acme:"],
    ["acme-web", "team-a/acme:"],
  ])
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

test("each pod takes connections only from the pods that use it; the web from anywhere", () => {
  const objects = render(...BASE, "--set", "localModel.enabled=true")
  const component = (labels: K8s) => labels["app.kubernetes.io/component"]
  const policies = objects.filter(o => o.kind === "NetworkPolicy")
  const allowed: Record<string, string[]> = {}
  for (const p of policies) {
    assert.deepEqual(p.spec.policyTypes, ["Ingress"])
    assert.equal(p.spec.podSelector.matchLabels["app.kubernetes.io/instance"], "acme")
    const from = (p.spec.ingress ?? []).flatMap((rule: K8s) =>
      rule.from.map((peer: K8s) => {
        assert.deepEqual(Object.keys(peer), ["podSelector"], "only the release's own pods")
        assert.equal(peer.podSelector.matchLabels["app.kubernetes.io/instance"], "acme")
        return component(peer.podSelector.matchLabels)
      }),
    )
    allowed[component(p.spec.podSelector.matchLabels)] = from.sort()
  }
  assert.deepEqual(allowed, {
    api: ["web"],
    identity: ["web"],
    indexer: [],
    model: ["api", "worker"],
    postgres: ["api", "indexer", "scheduler"],
    rabbitmq: ["api", "indexer", "scheduler", "worker"],
    scheduler: [],
    valkey: ["scheduler", "web"],
    worker: [],
  })
  // Every workload but the web has its policy, and each policy selects a workload's pods.
  const pods = workloads(objects).map(w => component(template(w).metadata.labels))
  assert.deepEqual(
    pods.filter(c => !(c in allowed)),
    ["web"],
  )

  const external = render(
    ...BASE,
    "--set",
    "postgres.external.host=db",
    "--set",
    "postgres.existingSecret=pg",
    "--set",
    "model.url=https://models.example.com/v1",
  ).filter(o => o.kind === "NetworkPolicy")
  assert.ok(!external.some(p => ["postgres", "model"].includes(component(p.metadata.labels))))
  assert.deepEqual(
    render(
      ...BASE,
      "--set",
      "localModel.enabled=true",
      "--set",
      "networkPolicy.enabled=false",
    ).filter(o => o.kind === "NetworkPolicy"),
    [],
  )
})

test("the scheduler's interval is at least 10 seconds", () => {
  assert.match(
    renderFails(
      ...BASE,
      "--set",
      "localModel.enabled=true",
      "--set",
      "scheduler.intervalSeconds=9",
    ),
    /scheduler.intervalSeconds must be at least 10/,
  )
  render(...BASE, "--set", "localModel.enabled=true", "--set", "scheduler.intervalSeconds=10")
})

// Pod templates by workload: a change to one restarts that workload's pods.
function podTemplates(objects: K8s[]): Record<string, K8s> {
  return Object.fromEntries(
    workloads(objects).map(w => [`${w.kind}/${w.metadata.name}`, template(w)]),
  )
}

test("a new chart version restarts no pod: the chart at 0.1.0 and 0.2.0 renders the same pod templates", () => {
  const dir = mkdtempSync(join(tmpdir(), "acme-chart-"))
  try {
    const charts = ["0.1.0", "0.2.0"].map(version => {
      const out = execFileSync(
        "helm",
        ["package", CHART, "--version", version, "--app-version", version, "--destination", dir],
        { encoding: "utf8" },
      )
      return out.trim().split(" ").pop() as string
    })
    const [older, newer] = charts.map(chart =>
      podTemplates(renderChart(chart, ...BASE, "--set", "localModel.enabled=true")),
    )
    assert.ok(Object.keys(older).length >= 10)
    assert.deepEqual(newer, older)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test("a new digest for one image changes only that workload's pod template", () => {
  const digest = `sha256:${"b".repeat(64)}`
  const before = podTemplates(render(...BASE, "--set", "localModel.enabled=true"))
  const after = podTemplates(
    render(...BASE, "--set", "localModel.enabled=true", "--set", `images.api.digest=${digest}`),
  )
  const changed = Object.keys(before).filter(
    name => JSON.stringify(before[name]) !== JSON.stringify(after[name]),
  )
  assert.deepEqual(changed, ["Deployment/acme-api"])
  assert.equal(
    after["Deployment/acme-api"].spec.containers[0].image,
    `registry.example.com/acme/api@${digest}`,
  )
})
