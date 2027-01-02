// Renders the chart with `helm template` and checks what the README and the enterprise settings
// promise for every workload. Run by ../test-chart.sh; needs helm.
import assert from "node:assert/strict"
import { execFileSync, spawnSync } from "node:child_process"
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import { parseAllDocuments } from "yaml"

const CHART = new URL("../chart", import.meta.url).pathname
const SERVICES = ["api", "web", "worker", "indexer", "scheduler"]
const OURS = [...SERVICES, "model"]
const VALUES = ["-f", new URL("../install.yaml", import.meta.url).pathname]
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
  const out = execFileSync("helm", ["template", "acme", chart, ...VALUES, ...args], {
    encoding: "utf8",
  })
  return parseAllDocuments(out)
    .map(d => d.toJS())
    .filter(Boolean)
}

function renderFails(...args: string[]): string {
  try {
    execFileSync("helm", ["template", "acme", CHART, ...VALUES, ...args], {
      encoding: "utf8",
      stdio: "pipe",
    })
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

test("renders with the example address, using the in-chart model", () => {
  const objects = render(...BASE)
  assert.deepEqual(
    workloads(objects)
      .map(w => w.metadata.name)
      .sort(),
    [
      "acme-api",
      "acme-bootstrap-1",
      "acme-identity",
      "acme-migrate-1",
      "acme-model",
      "acme-postgres",
      "acme-postgres",
      "acme-rabbitmq",
      "acme-scheduler",
      "acme-valkey",
      "acme-web",
      "acme-worker",
    ],
  )
  const api = containers(workloads(objects).find(w => w.metadata.name === "acme-api"))[0]
  assert.equal(api.env.find((e: K8s) => e.name === "MODEL_URL").value, "http://acme-model:8080/v1")
  assert.match(
    renderFails(...BASE, "--set", "localModel.enabled=false"),
    /model.url must be set, or localModel.enabled=true/,
  )
})

test("model.url uses that endpoint and runs no model in the chart, even with localModel.enabled", () => {
  for (const extra of [[], ["--set", "localModel.enabled=true"]]) {
    const objects = render(...BASE, "--set", "model.url=https://models.example.com/v1", ...extra)
    assert.ok(!objects.some(o => o.metadata.name === "acme-model"), `acme-model with ${extra}`)
    assert.ok(!objects.some(o => o.kind === "NetworkPolicy" && o.metadata.name === "acme-model"))
    for (const name of ["acme-api", "acme-worker"]) {
      const c = containers(workloads(objects).find(w => w.metadata.name === name))[0]
      assert.equal(
        c.env.find((e: K8s) => e.name === "MODEL_URL").value,
        "https://models.example.com/v1",
      )
    }
  }
})

test("no cluster-scoped objects", () => {
  const kinds = new Set(render(...BASE).map(o => o.kind))
  assert.deepEqual([...kinds].sort(), [
    "ConfigMap",
    "Deployment",
    "Job",
    "NetworkPolicy",
    "Role",
    "RoleBinding",
    "Secret",
    "Service",
    "ServiceAccount",
    "StatefulSet",
  ])
})

test("every pod meets Pod Security restricted, and Acme's containers have read-only roots", () => {
  for (const w of workloads(render(...BASE))) {
    const pod = template(w).spec
    assert.equal(pod.securityContext.runAsNonRoot, true, w.metadata.name)
    assert.equal(pod.securityContext.seccompProfile.type, "RuntimeDefault", w.metadata.name)
    assert.deepEqual(pod.imagePullSecrets, undefined, w.metadata.name)
    for (const c of [...containers(w), ...(pod.initContainers ?? [])]) {
      assert.equal(c.securityContext.allowPrivilegeEscalation, false, c.name)
      assert.deepEqual(c.securityContext.capabilities, { drop: ["ALL"] }, c.name)
      assert.equal(c.securityContext.readOnlyRootFilesystem, true, c.name)
      if (w.kind !== "Job" && containers(w).includes(c))
        assert.ok(c.readinessProbe, `${c.name} has a readiness probe`)
      assert.ok(c.resources.requests.cpu && c.resources.requests.memory, c.name)
    }
    const component = w.metadata.labels["app.kubernetes.io/component"]
    if (OURS.includes(component)) {
      assert.equal(pod.securityContext.runAsUser, undefined, `${component}: the image's user`)
    }
  }
})

test("the two pods with a volume keep its files' rights through a restart", () => {
  const objects = render(...BASE)
  const owners = workloads(objects).filter(w => template(w).spec.securityContext.fsGroup !== undefined)
  assert.deepEqual(
    owners.map(w => w.metadata.name),
    ["acme-postgres", "acme-rabbitmq"],
  )
  for (const w of owners)
    assert.equal(template(w).spec.securityContext.fsGroupChangePolicy, "OnRootMismatch", w.metadata.name)
})

test("openshift.enabled leaves every pod's user and group to the cluster", () => {
  const objects = render(...BASE, "--set", "openshift.enabled=true")
  for (const w of workloads(objects)) {
    const sc = template(w).spec.securityContext
    assert.deepEqual(
      [sc.runAsUser, sc.runAsGroup, sc.fsGroup],
      [undefined, undefined, undefined],
      w.metadata.name,
    )
  }
  const route = render(...BASE, "--set", "openshift.route.enabled=true").find(
    o => o.kind === "Route",
  )
  assert.equal(route.spec.to.name, "acme-web")
})

test("Acme's Deployments roll one new pod at a time and keep the old one until it is ready", () => {
  for (const w of workloads(render(...BASE))) {
    const component = w.metadata.labels["app.kubernetes.io/component"]
    if (!OURS.includes(component)) continue
    assert.deepEqual(w.spec.strategy.rollingUpdate, { maxSurge: 1, maxUnavailable: 0 }, component)
  }
})

test("the release leaves shared settings to the installer", () => {
  const values = parseAllDocuments(readFileSync(join(CHART, "values.yaml"), "utf8"))[0].toJS()
  assert.deepEqual(values.global, {})
})

// Kubernetes prefers a container's own env to envFrom, so a LOG_LEVEL here would hide a log_level
// setting the vendor connects with envFrom; the services default to info when it is unset.
test("no container sets LOG_LEVEL itself, so a connected setting reaches the app", () => {
  for (const w of workloads(render(...BASE)))
    for (const c of containers(w))
      assert.ok(!(c.env ?? []).some((e: K8s) => e.name === "LOG_LEVEL"), `${w.metadata.name}/${c.name}`)
})

test("global settings reach every workload and every container", () => {
  const ca = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n"
  const objects = render(
    ...BASE,
    "--set",
    "global.imageRegistry=mirror.example.com:5000",
    "--set",
    "global.proxy=http://proxy:3128",
    "--set",
    "global.noProxy=.corp",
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
    if (w.kind === "Job") {
      // A pre-install hook runs before the chart creates the CA bundle.
      assert.equal(pod.volumes, undefined)
      assert.match(containers(w)[0].image, /^mirror\.example\.com:5000\//)
      continue
    }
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
  assert.equal(objects.find(o => o.metadata.name === "acme-ca-bundle").data["ca.crt"], ca)
})

test("each Node service starts its own release target without a chart command override", () => {
  const config = parseAllDocuments(
    readFileSync(new URL("../alien.yaml", import.meta.url), "utf8"),
  )[0].toJS()
  const objects = render(...BASE)
  for (const name of SERVICES) {
    const { build, helm } = config.images[name]
    assert.deepEqual(build, { context: "./src", target: name })
    for (const field of ["registry", "repository", "tag", "digest"]) {
      assert.equal(helm[field], `images.${name}.${field}`)
    }
    const service = objects.find(
      o => o.kind === "Deployment" && o.metadata.labels["app.kubernetes.io/component"] === name,
    )
    const container = containers(service)[0]
    assert.equal(container.image, `registry.example.com/acme/${name}:1`)
    assert.equal(container.command, undefined)
    assert.equal(container.args, undefined)
  }
  assert.equal(config.images.model.build, "./model")
})

test("each image is set on its own: a digest pins it, else the tag, else Acme's appVersion", () => {
  const digest = `sha256:${"a".repeat(64)}`
  const image = (objects: K8s[], name: string, kind = "Deployment") =>
    containers(workloads(objects).find(w => w.kind === kind && w.metadata.name === name))[0].image
  const objects = render(
    "--set",
    "images.api.registry=r.example.com",
    "--set",
    "images.api.repository=team/api",
    "--set",
    "images.api.tag=7",
    "--set",
    `images.api.digest=${digest}`,
    "--set",
    "images.model.tag=7",
    "--set",
    "images.postgres.digest=",
  )
  const appVersion = execFileSync("helm", ["show", "chart", CHART], { encoding: "utf8" }).match(
    /^appVersion: "?([^"\n]+)"?$/m,
  )?.[1]
  assert.equal(image(objects, "acme-api"), `r.example.com/team/api@${digest}`)
  assert.equal(image(objects, "acme-model"), "acme/model:7")
  assert.equal(image(render(), "acme-worker"), `acme/worker:${appVersion}`)
  assert.equal(image(objects, "acme-postgres", "StatefulSet"), "docker.io/pgvector/pgvector:pg16")
  assert.match(
    renderFails(...BASE, "--set", "images.valkey.digest=", "--set", "images.valkey.tag="),
    /images.valkey.tag or images.valkey.digest must be set/,
  )
})

test("global.priorityClassName reaches every workload's pods", () => {
  for (const w of workloads(render(...BASE)))
    assert.equal(template(w).spec.priorityClassName, undefined, w.metadata.name)
  const objects = render(...BASE, "--set", "global.priorityClassName=acme-high")
  assert.equal(workloads(objects).length, 12)
  for (const w of workloads(objects))
    assert.equal(template(w).spec.priorityClassName, "acme-high", w.metadata.name)
})

test("two renders of the same release are the same, but for the generated Secrets' values", () => {
  // Helm's lookup reads the generated Secrets back in a cluster; `helm template` cannot, so their
  // values are new each time. Nothing else may change: no install or upgrade flag, time.
  const args = [...BASE]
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
    execFileSync("helm", ["template", "acme", CHART, ...VALUES, ...own, ...extra], {
      encoding: "utf8",
    })
  assert.equal(out([]), out(["--is-upgrade"]))
  for (const file of readdirSync(join(CHART, "templates"))) {
    const text = readFileSync(join(CHART, "templates", file), "utf8")
    assert.doesNotMatch(
      text,
      /\.Release\.(IsInstall|IsUpgrade)|\b(now|date|dateInZone|unixEpoch)\b/,
      file,
    )
  }
})

test("generated Secrets are kept on uninstall; existingSecret replaces each", () => {
  const generated = render(...BASE).filter(o => o.kind === "Secret")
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
    ["acme-bootstrap", "acme-identity-config"],
  )
  const refs = new Set<string>()
  for (const w of workloads(own))
    for (const c of containers(w))
      for (const e of c.env ?? [])
        if (e.valueFrom?.secretKeyRef) refs.add(e.valueFrom.secretKeyRef.name)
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
    [
      "acme-api",
      "acme-bootstrap-1",
      "acme-identity",
      "acme-migrate-1",
      "acme-postgres",
      "acme-scheduler",
      "acme-web",
      "acme-worker",
    ],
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
  const objects = render(...BASE)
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
    postgres: ["api", "indexer", "scheduler", "worker"],
    rabbitmq: ["api", "indexer", "scheduler", "worker"],
    scheduler: [],
    valkey: ["scheduler", "web"],
    worker: [],
  })
  // Every workload but the web has its policy, and each policy selects a workload's pods.
  const pods = workloads(objects)
    .filter(w => w.kind !== "Job")
    .map(w => component(template(w).metadata.labels))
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
    render(...BASE, "--set", "networkPolicy.enabled=false").filter(o => o.kind === "NetworkPolicy"),
    [],
  )
})

test("the scheduler's interval is at least 10 seconds", () => {
  assert.match(
    renderFails(...BASE, "--set", "scheduler.intervalSeconds=9"),
    /scheduler.intervalSeconds must be at least 10/,
  )
  render(...BASE, "--set", "scheduler.intervalSeconds=10")
})

// Pod templates by workload: a change to one restarts that workload's pods.
function podTemplates(objects: K8s[]): Record<string, K8s> {
  return Object.fromEntries(
    workloads(objects).map(w => [`${w.kind}/${w.metadata.name}`, template(w)]),
  )
}

test("a new chart version rolls every workload", () => {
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
    const [older, newer] = charts.map(chart => podTemplates(renderChart(chart, ...BASE)))
    assert.ok(Object.keys(older).length >= 10)
    for (const name of Object.keys(older)) {
      assert.equal(older[name].metadata.annotations["acme.example/chart-version"], "0.1.0")
      assert.equal(newer[name].metadata.annotations["acme.example/chart-version"], "0.2.0")
    }
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test("a new digest for one image changes only that workload's pod template", () => {
  const digest = `sha256:${"b".repeat(64)}`
  const before = podTemplates(render(...BASE))
  const after = podTemplates(render(...BASE, "--set", `images.model.digest=${digest}`))
  const changed = Object.keys(before).filter(
    name => JSON.stringify(before[name]) !== JSON.stringify(after[name]),
  )
  assert.deepEqual(changed, ["Deployment/acme-model"])
  assert.equal(
    after["Deployment/acme-model"].spec.containers[0].image,
    `registry.example.com/acme/model@${digest}`,
  )
})

test("the install needs an address and a supported Postgres tag even with a digest", () => {
  assert.match(renderFails("--set", "publicUrl="), /publicUrl must be set/)
  assert.match(
    renderFails(...BASE, "--set", "images.postgres.tag=unknown"),
    /unsupported Postgres tag/,
  )
})

test("the migration runs before each revision and can take over ten minutes", () => {
  const objects = render(...BASE, "--set", "migration.sleepSeconds=605")
  const revision = objects.find(o => o.kind === "ConfigMap" && o.metadata.name === "acme-release")
  assert.equal(revision.data.revision, "1")
  const job = objects.find(o => o.kind === "Job" && o.metadata.name === "acme-migrate-1")
  assert.equal(job.metadata.annotations["helm.sh/hook"], "pre-install,pre-upgrade")
  assert.ok(
    Number(job.metadata.annotations["helm.sh/hook-weight"] ?? 0) > -80,
    "migration must follow registration",
  )
  assert.equal(
    job.metadata.annotations["helm.sh/hook-delete-policy"],
    "before-hook-creation,hook-succeeded",
  )
  assert.equal(containers(job)[0].image, "registry.example.com/acme/api:1")
  assert.deepEqual(containers(job)[0].args, ["605"])
})

test("each service has its own account and database clients wait for Postgres", () => {
  const objects = render(...BASE)
  const names = new Set<string>()
  for (const w of workloads(objects).filter(w => w.kind !== "Job")) {
    const component = w.metadata.labels["app.kubernetes.io/component"]
    const pod = template(w).spec
    const name = pod.serviceAccountName
    assert.equal(name, "acme-" + component)
    assert.ok(objects.some(o => o.kind === "ServiceAccount" && o.metadata.name === name))
    assert.equal(pod.automountServiceAccountToken, component === "scheduler")
    names.add(name)
    const wait = pod.initContainers?.find((c: K8s) => c.name === "wait-postgres")
    if (["api", "worker", "indexer", "scheduler"].includes(component)) {
      assert.equal(wait.image, `registry.example.com/acme/${component}:1`)
      assert.equal(wait.env.find((e: K8s) => e.name === "PGHOST").value, "acme-postgres")
    } else assert.equal(wait, undefined)
  }
  assert.equal(names.size, 10)
})

test("the copied Postgres image has a supported vendor tag and a separate digest", () => {
  const config = parseAllDocuments(
    readFileSync(new URL("../alien.yaml", import.meta.url), "utf8"),
  )[0].toJS()
  const { from, helm } = config.images.postgres
  const [ref, digest] = from.split("@")
  const tag = ref.split(":").at(-1)
  assert.equal(tag, "pg16")
  assert.match(digest, /^sha256:[0-9a-f]{64}$/)
  assert.equal(helm.tag, "images.postgres.tag")
  assert.equal(helm.digest, "images.postgres.digest")
  const objects = render("--set", `${helm.tag}=${tag},${helm.digest}=${digest}`)
  const db = objects.find(o => o.kind === "StatefulSet" && o.metadata.name === "acme-postgres")
  assert.equal(containers(db)[0].image, `docker.io/pgvector/pgvector@${digest}`)
})

test("only the bootstrap Job can populate the mounted key", () => {
  const objects = render(...BASE, "--namespace", "team-a")
  const find = (kind: string) =>
    objects.find(o => o.kind === kind && o.metadata.name === "acme-bootstrap")
  assert.deepEqual(find("Role").rules, [
    {
      apiGroups: [""],
      resources: ["secrets"],
      resourceNames: ["acme-bootstrap"],
      verbs: ["patch"],
    },
  ])
  assert.deepEqual(find("RoleBinding").subjects, [
    { kind: "ServiceAccount", name: "acme-bootstrap", namespace: "team-a" },
  ])
  assert.equal(find("RoleBinding").roleRef.name, "acme-bootstrap")
  assert.equal(find("Secret").data, undefined)
  const job = objects.find(o => o.kind === "Job" && o.metadata.name === "acme-bootstrap-1")
  // An upgrade can reuse an older image. Only the existing Kubernetes helper is needed.
  const cwd = mkdtempSync(join(tmpdir(), "bootstrap-job-"))
  try {
    mkdirSync(join(cwd, "lib"))
    writeFileSync(join(cwd, "lib/kubernetes.ts"), `
      import assert from "node:assert/strict"
      export function writeResource(method, api, path, body) {
        assert.deepEqual([method, api, path], ["PATCH", "api/v1", "secrets/acme-bootstrap"])
        const { data } = JSON.parse(body)
        assert.equal(Buffer.from(data.key, "base64").length, 32)
        assert.equal(Buffer.from(data.revision, "base64").toString(), "1")
        console.log("patched")
      }
    `)
    const [command, ...args] = containers(job)[0].command
    assert.equal(execFileSync(command, args, { cwd, encoding: "utf8" }), "patched\n")
  } finally {
    rmSync(cwd, { recursive: true, force: true })
  }
  for (const w of workloads(objects)) {
    const pod = template(w).spec
    const bootstrap = w.metadata.name === "acme-bootstrap-1"
    assert.equal(
      pod.automountServiceAccountToken,
      bootstrap || w.metadata.name === "acme-scheduler",
    )
    if (bootstrap) assert.equal(pod.serviceAccountName, "acme-bootstrap")
    if (!["api", "web", "worker", "scheduler", "indexer"].includes(containers(w)[0].name)) continue
    const init = pod.initContainers[0]
    assert.equal(init.name, "wait-bootstrap")
    const volume = pod.volumes.find((v: K8s) => v.name === init.volumeMounts[0].name)
    assert.deepEqual(volume.secret, { secretName: "acme-bootstrap", optional: true })
  }
})

test("the bootstrap reader waits for this revision even if the previous key remains", () => {
  const api = render().find(o => o.kind === "Deployment" && o.metadata.name === "acme-api")
  const [shell, flags, script] = template(api).spec.initContainers[0].command
  const dir = mkdtempSync(join(tmpdir(), "acme-reader-"))
  try {
    writeFileSync(join(dir, "key"), "present")
    const read = (revision: string) => {
      writeFileSync(join(dir, "revision"), revision)
      // Use the rendered reader with a shorter deadline and a temporary volume.
      const probe = script.replaceAll("/bootstrap/", "./").replace("timeout 180", "timeout 1")
      return spawnSync(shell, [flags, probe], { cwd: dir, timeout: 5000 }).status
    }
    assert.equal(read("11"), 1)
    assert.equal(read("1"), 0)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test("a bootstrap timeout names the missing Secret and key", () => {
  const api = render().find(o => o.kind === "Deployment" && o.metadata.name === "acme-api")
  const [shell, flags, script] = template(api).spec.initContainers[0].command
  const result = spawnSync(shell, [flags, `timeout() { return 124; }\n${script}`], {
    encoding: "utf8",
  })
  assert.notEqual(result.status, 0)
  assert.match(result.stderr, /Secret acme-bootstrap .*key for revision 1/)
})

test("the scheduler submits a tokenless batch Job with the rewritten scheduler image and pull secret", () => {
  const digest = "sha256:" + "a".repeat(64)
  const objects = render(
    ...BASE,
    "--namespace",
    "team-a",
    "--set",
    `images.scheduler.digest=${digest},imagePullSecrets[0].name=acme-pull`,
  )
  const find = (kind: string) =>
    objects.find(o => o.kind === kind && o.metadata.name === "acme-scheduler")
  const scheduler = containers(find("Deployment"))[0]
  const job = JSON.parse(scheduler.env.find((e: K8s) => e.name === "BATCH_JOB").value)
  const pod = template(job).spec
  assert.equal(pod.containers[0].image, scheduler.image)
  assert.equal(pod.containers[0].imagePullPolicy, "Always")
  assert.equal(pod.containers[0].image, `registry.example.com/acme/scheduler@${digest}`)
  assert.deepEqual(pod.imagePullSecrets, [{ name: "acme-pull" }])
  assert.equal(pod.automountServiceAccountToken, false)
  assert.deepEqual(find("Role").rules, [
    {
      apiGroups: ["batch"],
      resources: ["jobs"],
      verbs: ["create", "get", "list", "delete"],
    },
  ])
  assert.deepEqual(find("RoleBinding").subjects, [
    { kind: "ServiceAccount", name: "acme-scheduler", namespace: "team-a" },
  ])
  assert.equal(find("RoleBinding").roleRef.name, "acme-scheduler")
})
