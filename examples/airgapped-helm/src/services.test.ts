import assert from "node:assert/strict"
import { type ChildProcess, execFile, spawn } from "node:child_process"
import { randomBytes } from "node:crypto"
import { once } from "node:events"
import { createServer as createHttpServer, type Server } from "node:http"
import { connect, createServer, type Socket } from "node:net"
import { after, before, describe, test } from "node:test"
import { promisify } from "node:util"
import { Redis } from "ioredis"
import pg from "pg"
import { migrate } from "./lib/db.ts"
import { Broker, rabbitmqNames } from "./lib/queue.ts"

function required(name: string) {
  const value = process.env[name]
  if (!value) throw new Error(`${name} is required: run ./test.sh, which starts the containers`)
  return value
}

const ADMIN_URL = required("TEST_POSTGRES")
const RABBITMQ_PORT = required("TEST_RABBITMQ_PORT")
const RABBITMQ_CONTAINER = required("TEST_RABBITMQ_CONTAINER")
const VALKEY_PORT = required("TEST_VALKEY_PORT")
const DEX_URL = required("TEST_DEX_URL")
const WEB_PORT = required("TEST_WEB_PORT")

// The services read their passwords from the environment, as the chart sets them. This one holds
// the characters that break a URL.
const PG_PASSWORD = "p@ss/w#rd%25:?&"
const pgRole = `acme_${process.pid}`
const pgDatabase = `acme_${process.pid}`
const MODEL_KEY = "model-test-key"

interface Service {
  name: string
  url: string
  lines: string[]
  process: ChildProcess
  exits: (number | null)[]
}

async function freePort(): Promise<number> {
  const server = createServer().listen(0)
  await once(server, "listening")
  const address = server.address()
  assert.ok(address && typeof address === "object")
  server.close()
  return address.port
}

function sleep(ms: number) {
  return new Promise(resolve => setTimeout(resolve, ms))
}

let model: ModelStub

function baseEnv(): Record<string, string> {
  return {
    PATH: process.env.PATH ?? "",
    PGHOST: "127.0.0.1",
    PGPORT: new URL(ADMIN_URL).port,
    PGDATABASE: pgDatabase,
    PGUSER: pgRole,
    PGPASSWORD: PG_PASSWORD,
    RABBITMQ_HOST: "127.0.0.1",
    RABBITMQ_PORT,
    RABBITMQ_USER: "acme",
    RABBITMQ_PASSWORD: "rabbit-test",
    VALKEY_HOST: "127.0.0.1",
    VALKEY_PORT,
    VALKEY_PASSWORD: "valkey-test",
    VALKEY_KEY_PREFIX: "test/acme:",
    MODEL_URL: `${model.url}/v1`,
    MODEL_CHAT_MODEL: "stub-chat",
    MODEL_EMBEDDING_MODEL: "stub-embeddings",
    MODEL_API_KEY: MODEL_KEY,
  }
}

async function spawnService(name: string, env: Record<string, string> = {}, port?: number) {
  const listen = port ?? (await freePort())
  const child = spawn(process.execPath, [`${name}.ts`], {
    env: { ...baseEnv(), PORT: String(listen), ...env },
    stdio: ["ignore", "pipe", "inherit"],
  })
  const service: Service = {
    name,
    url: `http://127.0.0.1:${listen}`,
    lines: [],
    process: child,
    exits: [],
  }
  let partial = ""
  child.stdout?.on("data", (chunk: Buffer) => {
    const parts = (partial + chunk.toString("utf8")).split("\n")
    partial = parts.pop() ?? ""
    service.lines.push(...parts)
  })
  child.on("exit", code => service.exits.push(code))
  return service
}

async function waitHealthy(service: Service, deadlineMs = 30_000) {
  const deadline = Date.now() + deadlineMs
  for (;;) {
    assert.deepEqual(service.exits, [], `${service.name} exited: ${service.lines.join("\n")}`)
    assert.ok(
      Date.now() < deadline,
      `${service.name} never became healthy: ${service.lines.join("\n")}`,
    )
    // Refused until the service listens.
    const res = await fetch(`${service.url}/healthz`).catch(() => undefined)
    if (res?.status === 200) return
    if (res) assert.equal(res.status, 503)
    await sleep(100)
  }
}

async function startService(name: string, env: Record<string, string> = {}, port?: number) {
  const service = await spawnService(name, env, port)
  await waitHealthy(service)
  return service
}

async function stopService(service: Service) {
  if (service.exits.length > 0) return
  service.process.kill("SIGTERM")
  const [code] = await once(service.process, "exit")
  assert.equal(code, 0, `${service.name} exits cleanly on SIGTERM`)
}

async function eventually<T>(what: string, check: () => Promise<T | undefined>, ms = 20_000) {
  const deadline = Date.now() + ms
  for (;;) {
    const value = await check()
    if (value !== undefined) return value
    assert.ok(Date.now() < deadline, `timed out waiting for ${what}`)
    await sleep(100)
  }
}

function logLine(service: Service, pattern: RegExp) {
  return eventually(`${service.name} log ${pattern}`, async () =>
    service.lines.find(l => pattern.test(l)),
  )
}

/**
 * An OpenAI-compatible model in the test process. Its embedding counts words in 16 buckets, so
 * texts that share words are close; its chat answer names the system prompt's documents.
 */
interface ModelStub {
  url: string
  server: Server
  requests: { path: string; authorization: string | undefined; body: Record<string, unknown> }[]
  failNext: number
  /** While set, the model answers only once it resolves: a request in flight. */
  hold: Promise<void> | undefined
}

function stubEmbedding(text: string) {
  const vector = new Array(16).fill(0)
  for (const word of text.toLowerCase().match(/[a-z]+/g) ?? []) {
    let h = 0
    for (const c of word) h = (h * 31 + c.charCodeAt(0)) % 16
    vector[h] += 1
  }
  vector[15] += 0.01
  return vector
}

async function startModel(): Promise<ModelStub> {
  const stub: ModelStub = {
    url: "",
    server: undefined as unknown as Server,
    requests: [],
    failNext: 0,
    hold: undefined,
  }
  stub.server = createHttpServer(async (req, res) => {
    const chunks: Buffer[] = []
    for await (const chunk of req) chunks.push(chunk as Buffer)
    const body = JSON.parse(Buffer.concat(chunks).toString("utf8") || "{}")
    stub.requests.push({ path: req.url ?? "", authorization: req.headers.authorization, body })
    if (stub.hold) await stub.hold
    if (stub.failNext > 0) {
      stub.failNext--
      res.writeHead(503).end("model loading")
      return
    }
    res.setHeader("content-type", "application/json")
    if (req.url === "/v1/embeddings") {
      res.end(JSON.stringify({ data: [{ embedding: stubEmbedding(String(body.input)) }] }))
    } else if (req.url === "/v1/chat/completions") {
      const [system, user] = body.messages as { content: string }[]
      const documents = system.content.split("\n").filter(l => l.startsWith("- ")).length
      res.end(
        JSON.stringify({
          choices: [
            { message: { content: `answer to "${user.content}" from ${documents} documents` } },
          ],
        }),
      )
    } else {
      res.writeHead(404).end()
    }
  })
  stub.server.listen(0, "127.0.0.1")
  await once(stub.server, "listening")
  const address = stub.server.address()
  assert.ok(address && typeof address === "object")
  stub.url = `http://127.0.0.1:${address.port}`
  return stub
}

/**
 * A TCP proxy that opens late, the way a dependency comes up after the service. After `cutOn(text)`
 * it drops the connection, instead of forwarding, the first time the client sends `text`: the
 * broker going away in the middle of a publish.
 */
async function tcpProxy(targetPort: number) {
  const port = await freePort()
  const sockets = new Set<Socket>()
  let cut: string | undefined
  const server = createServer(socket => {
    const upstream = connect(targetPort, "127.0.0.1")
    const drop = () => {
      socket.destroy()
      upstream.destroy()
    }
    for (const s of [socket, upstream]) {
      sockets.add(s)
      s.on("close", () => sockets.delete(s))
      s.on("error", drop)
    }
    socket.on("data", (chunk: Buffer) => {
      if (cut !== undefined && chunk.includes(cut)) {
        cut = undefined
        drop()
      } else upstream.write(chunk)
    })
    socket.on("end", () => upstream.end())
    upstream.pipe(socket)
  })
  return {
    port: String(port),
    cutOn: (text: string) => {
      cut = text
    },
    open: async () => {
      server.listen(port, "127.0.0.1")
      await once(server, "listening")
    },
    close: () => {
      for (const s of sockets) s.destroy()
      server.close()
    },
  }
}

const admin = new pg.Client({ connectionString: ADMIN_URL })

/** The test database, as the admin. */
function dbUrl() {
  const url = new URL(ADMIN_URL)
  url.pathname = `/${pgDatabase}`
  return url.toString()
}
let db: pg.Client

before(async () => {
  model = await startModel()
  await admin.connect()
  // An ordinary role that owns its database, as with an external Postgres, where an admin creates
  // the vector extension once: it is not a trusted extension.
  await admin.query(`create role ${pgRole} login password '${PG_PASSWORD}'`)
  await admin.query(`create database ${pgDatabase} owner ${pgRole}`)
  db = new pg.Client({ connectionString: dbUrl() })
  await db.connect()
  await db.query("create extension vector")
})

after(async () => {
  await db.end()
  await admin.query(`drop database ${pgDatabase} with (force)`)
  await admin.query(`drop role ${pgRole}`)
  await admin.end()
  model.server.close()
})

async function documentRow(id: number) {
  const { rows } = await db.query(
    `select status, answer, embedding_model, vector_dims(embedding) as dims from documents where id = $1`,
    [id],
  )
  return rows[0]
}

async function postDocument(api: Service, text: string) {
  const res = await fetch(`${api.url}/documents`, {
    method: "POST",
    body: JSON.stringify({ text }),
  })
  assert.equal(res.status, 201)
  const document = await res.json()
  assert.equal(document.status, "queued")
  assert.equal(document.text, text)
  return document as { id: number }
}

async function ready(api: Service, id: number) {
  return eventually(`document ${id} ready`, async () => {
    const res = await fetch(`${api.url}/documents/${id}`)
    assert.equal(res.status, 200)
    const document = await res.json()
    return document.status === "ready" ? document : undefined
  })
}

describe("documents through the queue", () => {
  let api: Service
  let worker: Service
  let indexer: Service

  before(async () => {
    ;[api, worker, indexer] = await Promise.all(
      ["api", "worker", "indexer"].map(name => startService(name)),
    )
  })

  after(async () => {
    await Promise.all([api, worker, indexer].map(stopService))
  })

  test("a document goes api, worker, model, indexer, and comes back with the model's answer", async () => {
    model.requests.length = 0
    const { id } = await postDocument(api, "The cat sat on the mat")
    const document = await ready(api, id)
    assert.equal(document.answer, 'answer to "The cat sat on the mat" from 0 documents')
    assert.ok(!Number.isNaN(Date.parse(document.embeddedAt)))

    assert.deepEqual(await documentRow(id), {
      status: "ready",
      answer: document.answer,
      embedding_model: "stub-embeddings",
      dims: 16,
    })
    await logLine(worker, new RegExp(`^worker document=${id} calling the model$`))
    await logLine(worker, new RegExp(`^worker document=${id} embedded dims=16 duration_ms=\\d+$`))
    await logLine(indexer, new RegExp(`^indexer document=${id} stored=true dims=16$`))
    assert.deepEqual(
      model.requests.map(r => [r.path, r.authorization, r.body.model]),
      [
        ["/v1/embeddings", `Bearer ${MODEL_KEY}`, "stub-embeddings"],
        ["/v1/chat/completions", `Bearer ${MODEL_KEY}`, "stub-chat"],
      ],
    )
  })

  test("GET /search ranks the closest document first; POST /ask answers from the closest", async () => {
    const rockets = await postDocument(api, "Rockets launch satellites into orbit")
    const cats = await postDocument(api, "A cat naps on a warm mat")
    await ready(api, rockets.id)
    await ready(api, cats.id)

    const search = await fetch(`${api.url}/search?q=${encodeURIComponent("cat mat")}`)
    assert.equal(search.status, 200)
    const matches = (await search.json()) as { id: number; distance: number }[]
    assert.ok(matches.length >= 3)
    assert.notEqual(matches[0].id, rockets.id)
    assert.equal(matches.at(-1)?.id, rockets.id, "the unrelated document ranks last")

    model.requests.length = 0
    const ask = await fetch(`${api.url}/ask`, {
      method: "POST",
      body: JSON.stringify({ question: "where does the cat sit?" }),
    })
    assert.equal(ask.status, 200)
    const { answer, sources } = await ask.json()
    assert.equal(answer, 'answer to "where does the cat sit?" from 3 documents')
    assert.equal(sources.length, 3)
    assert.ok(!sources.slice(0, 2).includes(rockets.id))
    const system = (model.requests[1].body.messages as { content: string }[])[0].content
    assert.match(system, /cat/)
  })

  test("DELETE /documents/:id removes the row through the indexer", async () => {
    const { id } = await postDocument(api, "short lived")
    await ready(api, id)
    const res = await fetch(`${api.url}/documents/${id}`, { method: "DELETE" })
    assert.equal(res.status, 202)
    await logLine(indexer, new RegExp(`^indexer document=${id} deleted=true$`))
    assert.equal(await documentRow(id), undefined)
    assert.equal((await fetch(`${api.url}/documents/${id}`)).status, 404)
    assert.equal((await fetch(`${api.url}/documents/${id}`, { method: "DELETE" })).status, 404)
  })

  test("a model that is down delays the document; the worker retries and does not exit", async () => {
    model.failNext = 2
    const { id } = await postDocument(api, "patience is a virtue")
    await logLine(
      worker,
      /^acme.worker: key=document.created failed, retrying in 5s: model \/v1\/embeddings answered 503/,
    )
    const document = await ready(api, id)
    assert.match(document.answer, /patience/)
    assert.deepEqual(worker.exits, [])
  })

  test("bad input is refused and nothing is stored", async () => {
    const before = (await db.query("select count(*)::int as n from documents")).rows[0].n
    for (const body of [
      "{}",
      '{"text": ""}',
      "text=x",
      JSON.stringify({ text: "x".repeat(4001) }),
    ]) {
      const res = await fetch(`${api.url}/documents`, { method: "POST", body })
      assert.equal(res.status, 400, body.slice(0, 20))
    }
    assert.equal((await fetch(`${api.url}/search`)).status, 400)
    assert.equal((await fetch(`${api.url}/documents/abc`)).status, 404)
    assert.equal((await fetch(`${api.url}/nope`)).status, 404)
    assert.equal((await fetch(`${api.url}/search?q=x`, { method: "POST" })).status, 405)
    const after = (await db.query("select count(*)::int as n from documents")).rows[0].n
    assert.equal(after, before)
  })

  test("each request logs method, path with query string, status and duration", async () => {
    await fetch(`${api.url}/documents?limit=5&x=y`)
    await logLine(api, /^method=GET path=\/documents\?limit=5&x=y status=200 duration_ms=\d+$/)
    await fetch(`${api.url}/nope?q=1`)
    await logLine(api, /^method=GET path=\/nope\?q=1 status=404 duration_ms=\d+$/)
    await fetch(`${worker.url}/healthz`)
    await logLine(worker, /^method=GET path=\/healthz status=200 duration_ms=\d+$/)
  })
})

describe("scheduler", () => {
  test("one run per interval across two replicas, logged and recorded, re-embedding stale rows", async () => {
    const [worker, indexer, api] = await Promise.all(
      ["worker", "indexer", "api"].map(name => startService(name)),
    )
    const { id } = await postDocument(api, "an old embedding")
    await ready(api, id)
    await db.query(
      "update documents set embedding_model = 'old-model', created_at = now() - interval '1 hour' where id = $1",
      [id],
    )
    await db.query("delete from scheduler_runs")

    const started = Date.now()
    const env = { SCHEDULER_INTERVAL_SECONDS: "2" }
    const schedulers = await Promise.all([
      startService("scheduler", env),
      startService("scheduler", env),
    ])
    try {
      await eventually("stale row re-embedded", async () => {
        const row = await documentRow(id)
        return row.embedding_model === "stub-embeddings" ? row : undefined
      })
      await sleep(5_000)
      const elapsed = (Date.now() - started) / 1000
      const runs = (await db.query("select requeued from scheduler_runs order by id")).rows
      const lines = schedulers.flatMap(s =>
        s.lines.filter(l => /^scheduler run=\d+ requeued=\d+$/.test(l)),
      )
      assert.ok(runs.length >= 3, `${runs.length} runs in ${elapsed}s`)
      assert.ok(
        runs.length <= Math.floor(elapsed / 2) + 1,
        `${runs.length} runs in ${elapsed}s: two ran at once`,
      )
      assert.equal(lines.length, runs.length, "every run logs one line")
      assert.equal(runs[0].requeued, 1, "the first run requeued the stale row")
      assert.ok(
        runs.slice(1).every(r => r.requeued === 0),
        "later runs find nothing stale",
      )
      for (const s of schedulers) assert.ok(s.lines.includes("scheduler interval_seconds=2"))
    } finally {
      await Promise.all([...schedulers, worker, indexer, api].map(stopService))
    }
  })
})

describe("installs sharing one Valkey", () => {
  test("schedulers with different key prefixes each take their own lock", async () => {
    const started = Date.now()
    const schedulers = await Promise.all(
      ["one/acme:", "two/acme:"].map(prefix =>
        startService("scheduler", { SCHEDULER_INTERVAL_SECONDS: "2", VALKEY_KEY_PREFIX: prefix }),
      ),
    )
    try {
      const runs = (s: Service) => s.lines.filter(l => /^scheduler run=\d+ requeued=\d+$/.test(l))
      await eventually(
        "three runs in each install",
        async () => (schedulers.every(s => runs(s).length >= 3) ? true : undefined),
        15_000,
      )
      const elapsed = (Date.now() - started) / 1000
      const total = schedulers.reduce((sum, s) => sum + runs(s).length, 0)
      // One lock for both would allow one run per interval between them.
      assert.ok(total > Math.floor(elapsed / 2) + 1, `${total} runs in ${elapsed}s: one lock`)
    } finally {
      await Promise.all(schedulers.map(stopService))
    }
  })
})

describe("scheduler resend", () => {
  before(async () => {
    // The schema, as every service creates it at start (as its own role), before the first run.
    const pool = new pg.Pool({
      host: "127.0.0.1",
      port: Number(new URL(ADMIN_URL).port),
      database: pgDatabase,
      user: pgRole,
      password: PG_PASSWORD,
    })
    await migrate(pool)
    await pool.end()
  })

  test("runs inside the resend timeout send a document once, and stamp it", async () => {
    // No worker: the document stays queued, as with a model that is down.
    const { rows } = await db.query(
      "insert into documents (text, created_at) values ('waiting for the model', now() - interval '1 hour') returning id",
    )
    const id = rows[0].id
    await db.query("delete from scheduler_runs")
    const scheduler = await startService("scheduler", { SCHEDULER_INTERVAL_SECONDS: "2" })
    try {
      const runs = await eventually("three scheduler runs", async () => {
        const { rows } = await db.query("select requeued from scheduler_runs order by id")
        return rows.length >= 3 ? rows.map(r => r.requeued) : undefined
      })
      assert.deepEqual(runs.slice(0, 3), [1, 0, 0], "sent once, not once a run")
      const row = (
        await db.query(
          "select status, requeued_at > now() - interval '1 minute' as stamped from documents where id = $1",
          [id],
        )
      ).rows[0]
      assert.deepEqual(row, { status: "queued", stamped: true })
    } finally {
      await stopService(scheduler)
    }
    // The one message sent reaches a worker and finishes the document.
    const [worker, indexer] = await Promise.all(["worker", "indexer"].map(n => startService(n)))
    try {
      await eventually("the resent document embedded", async () => {
        const row = await documentRow(id)
        return row.status === "ready" ? row : undefined
      })
    } finally {
      await Promise.all([worker, indexer].map(stopService))
    }
  })
})

describe("rabbitmq restarts", () => {
  test("a restart while the worker waits on the model: the worker keeps running and the document finishes", async () => {
    const [api, worker, indexer] = await Promise.all(
      ["api", "worker", "indexer"].map(name => startService(name)),
    )
    let release = () => {}
    model.hold = new Promise(resolve => {
      release = resolve
    })
    try {
      const { id } = await postDocument(api, "survives a broker restart")
      await logLine(worker, new RegExp(`^worker document=${id} calling the model$`))
      await promisify(execFile)("docker", ["restart", RABBITMQ_CONTAINER])
      await logLine(worker, /^rabbitmq connection closed; reconnecting$/)
      // The model answers after the worker's channel is gone: the ack has nowhere to go.
      await Promise.all([api, worker, indexer].map(s => waitHealthy(s, 60_000)))
      model.hold = undefined
      release()
      await logLine(
        worker,
        /^acme.worker: key=document.created done, but the channel closed before the ack$/,
      )
      const document = await ready(api, id)
      assert.match(document.answer, /survives a broker restart/)
      assert.deepEqual(worker.exits, [])
      assert.deepEqual(
        [api, worker, indexer].map(s => s.exits),
        [[], [], []],
      )
    } finally {
      model.hold = undefined
      release()
      await Promise.all([api, worker, indexer].map(stopService))
    }
  })
})

describe("deletes", () => {
  test("a delete whose publish fails answers 503 and finishes after a scheduler run", async () => {
    const mqProxy = await tcpProxy(Number(RABBITMQ_PORT))
    await mqProxy.open()
    const [api, worker, indexer] = await Promise.all([
      startService("api", { RABBITMQ_PORT: mqProxy.port }),
      startService("worker"),
      startService("indexer"),
    ])
    let scheduler: Service | undefined
    try {
      const { id } = await postDocument(api, "deleted while the broker goes away")
      await ready(api, id)
      mqProxy.cutOn("document.deleted")
      const res = await fetch(`${api.url}/documents/${id}`, { method: "DELETE" })
      assert.equal(res.status, 503)
      assert.match(await res.text(), /the scheduler sends it again/)
      await logLine(api, new RegExp(`^api document.deleted id=${id} not published: `))
      await waitHealthy(api, 60_000)
      await sleep(1_000)
      assert.equal((await documentRow(id)).status, "deleting", "nothing reached the indexer")

      await db.query("update documents set requeued_at = now() - interval '1 hour' where id = $1", [
        id,
      ])
      scheduler = await startService("scheduler", { SCHEDULER_INTERVAL_SECONDS: "2" })
      await logLine(indexer, new RegExp(`^indexer document=${id} deleted=true$`))
      assert.equal(await documentRow(id), undefined)
      assert.deepEqual(
        [api, worker, indexer, scheduler].map(s => s.exits),
        [[], [], [], []],
      )
    } finally {
      await Promise.all([api, worker, indexer, ...(scheduler ? [scheduler] : [])].map(stopService))
      mqProxy.close()
    }
  })
})

describe("start", () => {
  test("the api waits for Postgres and RabbitMQ with /healthz 503, then serves without exiting", async () => {
    const pgProxy = await tcpProxy(Number(new URL(ADMIN_URL).port))
    const mqProxy = await tcpProxy(Number(RABBITMQ_PORT))
    const api = await spawnService("api", { PGPORT: pgProxy.port, RABBITMQ_PORT: mqProxy.port })
    try {
      const statuses: number[] = []
      while (statuses.length < 3) {
        const res = await fetch(`${api.url}/healthz`).catch(() => undefined)
        if (res) statuses.push(res.status)
        await sleep(200)
      }
      assert.deepEqual(new Set(statuses), new Set([503]))
      assert.equal((await fetch(`${api.url}/documents`)).status, 503)

      await pgProxy.open()
      await logLine(api, /^postgres ready attempt=\d+$/)
      assert.equal((await fetch(`${api.url}/healthz`)).status, 503, "still waiting for RabbitMQ")
      await mqProxy.open()
      await waitHealthy(api)
      assert.ok(api.lines.some(l => /^postgres not ready attempt=1: /.test(l)))
      assert.ok(api.lines.some(l => /^rabbitmq not ready attempt=1: /.test(l)))
      assert.ok(api.lines.some(l => /^rabbitmq ready attempt=\d+$/.test(l)))

      // RabbitMQ goes away and comes back: the api reports it and reconnects by itself.
      mqProxy.close()
      await eventually("api reports rabbitmq down", async () => {
        const res = await fetch(`${api.url}/healthz`)
        return res.status === 503 ? await res.text() : undefined
      })
      await mqProxy.open()
      await waitHealthy(api)
      assert.deepEqual(api.exits, [])
    } finally {
      await stopService(api)
      pgProxy.close()
      mqProxy.close()
    }
  })

  test("a missing setting or an unknown LOG_LEVEL stops a service at start", async () => {
    for (const [name, env] of [
      ["api", { MODEL_URL: "" }],
      ["web", { PUBLIC_URL: "" }],
      ["worker", { LOG_LEVEL: "loud" }],
    ] as const) {
      const service = await spawnService(name, env)
      const [code] = await once(service.process, "exit")
      assert.notEqual(code, 0, name)
    }
  })
})

describe("web", () => {
  let web: Service
  let api: Service
  const publicUrl = `http://127.0.0.1:${WEB_PORT}`

  before(async () => {
    api = await startService("api")
    web = await startService(
      "web",
      {
        PUBLIC_URL: publicUrl,
        API_URL: api.url,
        IDENTITY_URL: DEX_URL,
        OIDC_CLIENT_ID: "acme-web",
        OIDC_CLIENT_SECRET: "client-test",
      },
      Number(WEB_PORT),
    )
  })

  after(async () => {
    await Promise.all([web, api].map(stopService))
  })

  /**
   * A browser without JavaScript: follows redirects, keeps the web's cookie, and fills Dex's login
   * form. Every URL it opens is on the web's address.
   */
  async function signIn(password: string, stopAtCallback = false) {
    const jar = new Map<string, string>()
    const cookies = () => [...jar].map(([name, value]) => `${name}=${value}`).join("; ")
    let url = `${publicUrl}/`
    let init: RequestInit = {}
    for (let hop = 0; hop < 15; hop++) {
      assert.ok(url.startsWith(publicUrl), `the browser left the web's address: ${url}`)
      if (stopAtCallback && new URL(url).pathname === "/callback") {
        return { status: 0, body: "", cookie: cookies(), url }
      }
      const res = await fetch(url, {
        ...init,
        redirect: "manual",
        headers: { ...init.headers, cookie: cookies() },
      })
      for (const set of res.headers.getSetCookie()) {
        const [name, ...value] = set.split(";")[0].split("=")
        if (/Max-Age=0/.test(set)) jar.delete(name)
        else jar.set(name, value.join("="))
      }
      if (res.status >= 300 && res.status < 400) {
        url = new URL(res.headers.get("location") ?? "", url).toString()
        init = {}
        continue
      }
      const body = await res.text()
      const form = body.match(/<form[^>]*method="post"[^>]*action="([^"]+)"/)
      if (res.status === 200 && form && /name="password"/.test(body) && init.method === undefined) {
        url = new URL(form[1].replace(/&amp;/g, "&"), url).toString()
        init = {
          method: "POST",
          headers: { "content-type": "application/x-www-form-urlencoded" },
          body: new URLSearchParams({ login: "test@acme.example", password }).toString(),
        }
        continue
      }
      return { status: res.status, body, cookie: cookies(), url }
    }
    throw new Error("too many redirects")
  }

  test("signs in through Dex, then adds a document and sees the page", async () => {
    const first = await fetch(`${publicUrl}/`, { redirect: "manual" })
    assert.equal(first.status, 302)
    assert.equal(first.headers.get("location"), "/login")

    const { status, body, cookie } = await signIn("test-password")
    assert.equal(status, 200, body)
    assert.match(body, /Signed in as <b id="user">test@acme.example<\/b>/)
    assert.match(cookie, /^acme_session=[A-Za-z0-9_-]{43}$/)
    await logLine(web, /^web signed in user="test@acme.example"$/)

    const added = await fetch(`${publicUrl}/documents`, {
      method: "POST",
      redirect: "manual",
      headers: { cookie, "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({ text: "added through the web" }).toString(),
    })
    assert.equal(added.status, 302)
    const page = await (await fetch(`${publicUrl}/`, { headers: { cookie } })).text()
    assert.match(page, /added through the web/)

    const out = await fetch(`${publicUrl}/logout`, {
      method: "POST",
      redirect: "manual",
      headers: { cookie },
    })
    assert.equal(out.status, 302)
    assert.equal(
      out.headers.get("set-cookie"),
      "acme_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0",
      "cleared with the attributes it was set with",
    )
    const afterLogout = await fetch(`${publicUrl}/`, { redirect: "manual", headers: { cookie } })
    assert.equal(afterLogout.status, 302, "the session is gone after sign-out")
  })

  test("behind https, the session cookie is Secure when set and cleared; Dex never sees it", async () => {
    const seen: (string | undefined)[] = []
    const echo = createHttpServer((req, res) => {
      seen.push(req.headers.cookie)
      res.end("dex")
    })
    echo.listen(0, "127.0.0.1")
    await once(echo, "listening")
    const address = echo.address()
    assert.ok(address && typeof address === "object")
    const secureWeb = await startService("web", {
      PUBLIC_URL: "https://acme.example.com",
      API_URL: api.url,
      IDENTITY_URL: `http://127.0.0.1:${address.port}`,
      OIDC_CLIENT_ID: "acme-web",
      OIDC_CLIENT_SECRET: "client-test",
    })
    try {
      const id = randomBytes(32).toString("base64url")
      const session = `acme_session=${id}`
      for (const cookie of [`theme=dark; ${session}; lang=en`, session]) {
        const res = await fetch(`${secureWeb.url}/dex/auth`, { headers: { cookie } })
        assert.equal(await res.text(), "dex")
      }
      assert.deepEqual(seen, ["theme=dark; lang=en", undefined])

      // A session as sign-in stores it, so sign-out has one to end.
      const valkey = new Redis({ port: Number(VALKEY_PORT), password: "valkey-test" })
      await valkey.set(
        `test/acme:acme:session:${id}`,
        JSON.stringify({ user: "test@acme.example" }),
      )
      valkey.disconnect()
      const out = await fetch(`${secureWeb.url}/logout`, {
        method: "POST",
        redirect: "manual",
        headers: { cookie: session },
      })
      assert.equal(out.status, 302)
      assert.equal(
        out.headers.get("set-cookie"),
        "acme_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0; Secure",
      )
    } finally {
      await stopService(secureWeb)
      echo.close()
    }
  })

  test("a wrong password stays on Dex's login page and gets no session", async () => {
    const { body, cookie } = await signIn("wrong")
    assert.match(body, /Invalid Email Address and password/i)
    assert.match(cookie, /^acme_login=[A-Za-z0-9_-]{22}$/, "only the sign-in's own cookie")
  })

  test("a callback from a browser that did not start the sign-in is refused and makes no session", async () => {
    // An attacker signs in, stops before the callback, and sends the callback URL to a victim.
    const { url, cookie } = await signIn("test-password", true)
    assert.match(cookie, /^acme_login=[A-Za-z0-9_-]{22}$/)
    const signedIn = () => web.lines.filter(l => /^web signed in /.test(l)).length
    const before = signedIn()
    for (const victim of [undefined, "acme_login=AAAAAAAAAAAAAAAAAAAAAA"]) {
      const res = await fetch(url, {
        redirect: "manual",
        headers: victim ? { cookie: victim } : {},
      })
      assert.equal(res.status, 400)
      assert.match(await res.text(), /not started in this browser/)
      assert.deepEqual(res.headers.getSetCookie(), [
        "acme_login=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0",
      ])
    }
    assert.equal(signedIn(), before, "no session made")
    // The browser that started it signs in with the same callback, and its login cookie is cleared.
    const own = await fetch(url, { redirect: "manual", headers: { cookie } })
    assert.equal(own.status, 302)
    const set = own.headers.getSetCookie()
    assert.equal(set.length, 2)
    assert.match(
      set[0],
      /^acme_session=[A-Za-z0-9_-]{43}; HttpOnly; SameSite=Lax; Path=\/; Max-Age=28800$/,
    )
    assert.equal(set[1], "acme_login=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0")
  })

  test("a session is seen only by webs with the same key prefix", async () => {
    const { cookie } = await signIn("test-password")
    const env = {
      PUBLIC_URL: publicUrl,
      API_URL: api.url,
      IDENTITY_URL: DEX_URL,
      OIDC_CLIENT_ID: "acme-web",
      OIDC_CLIENT_SECRET: "client-test",
    }
    const [same, other] = await Promise.all([
      startService("web", env),
      startService("web", { ...env, VALKEY_KEY_PREFIX: "other/acme:" }),
    ])
    try {
      const sameRes = await fetch(`${same.url}/`, { redirect: "manual", headers: { cookie } })
      assert.equal(sameRes.status, 200, "the same install knows the session")
      const otherRes = await fetch(`${other.url}/`, { redirect: "manual", headers: { cookie } })
      assert.equal(otherRes.status, 302, "another install does not")
      assert.equal(otherRes.headers.get("location"), "/login")
    } finally {
      await Promise.all([same, other].map(stopService))
    }
  })

  test("a callback with an unknown state or a forged session is refused", async () => {
    const res = await fetch(`${publicUrl}/callback?code=x&state=forged`)
    assert.equal(res.status, 400)
    const forged = await fetch(`${publicUrl}/documents`, {
      method: "POST",
      headers: { cookie: `acme_session=${"a".repeat(43)}` },
      body: "text=x",
    })
    assert.equal(forged.status, 401)
  })
})

describe("rabbitmq prefix isolation", () => {
  test("distinct prefixes produce distinct exchange and queue names and isolate messages", async () => {
    assert.deepEqual(rabbitmqNames(undefined), {
      exchange: "acme",
      queues: { worker: "acme.worker", indexer: "acme.indexer" },
    })

    const namesA = rabbitmqNames("team-a-acme")
    const namesB = rabbitmqNames("team-b-acme")
    assert.notEqual(namesA.exchange, namesB.exchange)
    assert.notEqual(namesA.queues.worker, namesB.queues.worker)
    assert.notEqual(namesA.queues.indexer, namesB.queues.indexer)
    assert.deepEqual(namesA, {
      exchange: "team-a-acme",
      queues: { worker: "team-a-acme.worker", indexer: "team-a-acme.indexer" },
    })
    assert.deepEqual(namesB, {
      exchange: "team-b-acme",
      queues: { worker: "team-b-acme.worker", indexer: "team-b-acme.indexer" },
    })

    const savedEnv = {
      RABBITMQ_HOST: process.env.RABBITMQ_HOST,
      RABBITMQ_PORT: process.env.RABBITMQ_PORT,
      RABBITMQ_USER: process.env.RABBITMQ_USER,
      RABBITMQ_PASSWORD: process.env.RABBITMQ_PASSWORD,
    }
    process.env.RABBITMQ_HOST = "127.0.0.1"
    process.env.RABBITMQ_PORT = RABBITMQ_PORT
    process.env.RABBITMQ_USER = "acme"
    process.env.RABBITMQ_PASSWORD = "rabbit-test"

    const brokerA = new Broker("team-a-acme")
    const brokerB = new Broker("team-b-acme")
    const receivedA: number[] = []
    const receivedB: number[] = []
    try {
      await Promise.all([brokerA.connect(), brokerB.connect()])
      await brokerA.consume("worker", async (_key, message) => {
        receivedA.push(message.id)
      })
      await brokerB.consume("worker", async (_key, message) => {
        receivedB.push(message.id)
      })

      await brokerA.publish("document.created", { id: 101, text: "only for team A" })
      await eventually("team-a broker receives its message", async () =>
        receivedA.includes(101) ? true : undefined,
      )
      await sleep(250)
      assert.deepEqual(receivedA, [101])
      assert.deepEqual(receivedB, [], "team-b broker must not receive team-a messages")
    } finally {
      await Promise.all([brokerA.close(), brokerB.close()])
      for (const [k, v] of Object.entries(savedEnv)) {
        if (v === undefined) delete process.env[k]
        else process.env[k] = v
      }
    }
  })
})
