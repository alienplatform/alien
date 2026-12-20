import assert from "node:assert/strict"
import { type ChildProcess, spawn } from "node:child_process"
import { once } from "node:events"
import { connect, createServer } from "node:net"
import { after, before, describe, test } from "node:test"
import pg from "pg"

const ADMIN_URL = process.env.TEST_DATABASE_URL
if (!ADMIN_URL) {
  throw new Error("TEST_DATABASE_URL is required: run ./test.sh, which starts Postgres")
}

interface Api {
  url: string
  lines: string[]
  process: ChildProcess
}

async function freePort(): Promise<number> {
  const server = createServer().listen(0)
  await once(server, "listening")
  const address = server.address()
  assert.ok(address && typeof address === "object")
  server.close()
  return address.port
}

async function spawnApi(env: Record<string, string>): Promise<Api> {
  const port = await freePort()
  const child = spawn(process.execPath, ["server.ts"], {
    env: { PATH: process.env.PATH ?? "", PORT: String(port), PGPASSWORD: API_PASSWORD, ...env },
    stdio: ["ignore", "pipe", "inherit"],
  })
  const lines: string[] = []
  let partial = ""
  child.stdout?.on("data", (chunk: Buffer) => {
    const parts = (partial + chunk.toString("utf8")).split("\n")
    partial = parts.pop() ?? ""
    lines.push(...parts)
  })
  return { url: `http://127.0.0.1:${port}`, lines, process: child }
}

async function startApi(env: Record<string, string>): Promise<Api> {
  const api = await spawnApi(env)
  const { url, lines, process: child } = api
  const deadline = Date.now() + 10_000
  for (;;) {
    if (child.exitCode !== null) throw new Error(`api exited with ${child.exitCode}`)
    const res = await fetch(`${url}/healthz`).catch(() => undefined)
    if (res?.status === 200) break
    if (Date.now() > deadline) {
      child.kill("SIGKILL")
      throw new Error(`api did not become healthy; output: ${lines.join("\n")}`)
    }
    await new Promise(resolve => setTimeout(resolve, 50))
  }
  return api
}

async function stopApi(api: Api) {
  api.process.kill("SIGTERM")
  const [code] = await once(api.process, "exit")
  assert.equal(code, 0, "api exits cleanly on SIGTERM")
}

/** Waits until the api has written the request's log line, which it does after the response. */
async function logLine(api: Api, pattern: RegExp): Promise<string> {
  const deadline = Date.now() + 5_000
  for (;;) {
    const line = api.lines.find(l => pattern.test(l))
    if (line) return line
    if (Date.now() > deadline)
      throw new Error(`no log line matches ${pattern}: ${api.lines.join("\n")}`)
    await new Promise(resolve => setTimeout(resolve, 20))
  }
}

/** A TCP proxy to the test Postgres that can open late and can stop answering, like a hung server. */
async function pgProxy() {
  const target = new URL(ADMIN_URL as string)
  const port = await freePort()
  let hung = false
  const sockets = new Set<import("node:net").Socket>()
  const server = createServer(socket => {
    const upstream = connect(Number(target.port), target.hostname)
    for (const s of [socket, upstream]) {
      sockets.add(s)
      s.on("close", () => sockets.delete(s))
      s.on("error", () => {
        socket.destroy()
        upstream.destroy()
      })
    }
    socket.on("data", chunk => hung || upstream.write(chunk))
    upstream.on("data", chunk => hung || socket.write(chunk))
  })
  const url = new URL(apiUrl)
  url.hostname = "127.0.0.1"
  url.port = String(port)
  return {
    url: url.toString(),
    open: async () => {
      server.listen(port, "127.0.0.1")
      await once(server, "listening")
    },
    hang: () => {
      hung = true
    },
    close: () => {
      for (const s of sockets) s.destroy()
      server.close()
    },
  }
}

async function waitHealthy(api: Api, deadlineMs: number) {
  const deadline = Date.now() + deadlineMs
  for (;;) {
    assert.ok(Date.now() < deadline, `api never became healthy: ${api.lines.join("\n")}`)
    // Refused until the api listens.
    const res = await fetch(`${api.url}/healthz`).catch(() => undefined)
    if (res?.status === 200) return
    if (res) assert.equal(res.status, 503)
    await new Promise(resolve => setTimeout(resolve, 100))
  }
}

const admin = new pg.Client({ connectionString: ADMIN_URL })
const apiRole = `api_${process.pid}`
// The api reads its password from PGPASSWORD, as the chart sets it; DATABASE_URL carries none.
// It holds the characters that break a URL.
const API_PASSWORD = "p@ss/w#rd%25:?&"
const apiUrl = new URL(ADMIN_URL)
apiUrl.username = apiRole
apiUrl.password = ""

before(async () => {
  await admin.connect()
  await admin.query("drop table if exists items")
  await admin.query(`create role ${apiRole} login password '${API_PASSWORD}'`)
  await admin.query(`grant create on schema public to ${apiRole}`)
})

after(async () => {
  await admin.query("drop table if exists items")
  await admin.query(`drop owned by ${apiRole}`)
  await admin.query(`drop role ${apiRole}`)
  await admin.end()
})

describe("api", () => {
  let api: Api

  before(async () => {
    api = await startApi({ DATABASE_URL: apiUrl.toString() })
  })

  after(async () => {
    await stopApi(api)
  })

  test("GET /healthz is 200 ok while Postgres answers", async () => {
    const res = await fetch(`${api.url}/healthz`)
    assert.equal(res.status, 200)
    assert.equal(await res.text(), "ok")
  })

  test("GET /healthz is 503 when Postgres refuses the api, and 200 again after", async () => {
    await admin.query(`alter role ${apiRole} nologin`)
    await admin.query("select pg_terminate_backend(pid) from pg_stat_activity where usename = $1", [
      apiRole,
    ])
    try {
      const res = await fetch(`${api.url}/healthz`)
      assert.equal(res.status, 503)
      assert.equal(await res.text(), "postgres unreachable")
    } finally {
      await admin.query(`alter role ${apiRole} login`)
    }
    const res = await fetch(`${api.url}/healthz`)
    assert.equal(res.status, 200)
  })

  test("POST /items stores an item and GET /items returns it", async () => {
    const created = await fetch(`${api.url}/items`, {
      method: "POST",
      body: JSON.stringify({ name: "first" }),
    })
    assert.equal(created.status, 201)
    const item = await created.json()
    assert.equal(item.name, "first")
    assert.equal(typeof item.id, "number")
    assert.ok(!Number.isNaN(Date.parse(item.createdAt)))

    const listed = await fetch(`${api.url}/items`)
    assert.equal(listed.status, 200)
    assert.deepEqual(await listed.json(), [item])

    const { rows } = await admin.query("select name from items")
    assert.deepEqual(rows, [{ name: "first" }])
  })

  test("POST /items refuses a missing name and a body that is not JSON", async () => {
    const missing = await fetch(`${api.url}/items`, { method: "POST", body: "{}" })
    assert.equal(missing.status, 400)
    const notJson = await fetch(`${api.url}/items`, { method: "POST", body: "name=x" })
    assert.equal(notJson.status, 400)
    const { rows } = await admin.query("select count(*)::int as n from items")
    assert.equal(rows[0].n, 1)
  })

  test("POST /internal/reindex logs exactly one reindex line and returns 202", async () => {
    const res = await fetch(`${api.url}/internal/reindex`, {
      method: "POST",
      body: JSON.stringify({ repoId: "repo-42" }),
    })
    assert.equal(res.status, 202)
    await logLine(api, /^method=POST path=\/internal\/reindex status=202 /)
    assert.deepEqual(
      api.lines.filter(l => l.includes("reindex repo=")),
      ["reindex repo=repo-42"],
    )

    const bad = await fetch(`${api.url}/internal/reindex`, {
      method: "POST",
      body: JSON.stringify({ repoId: "a b\nreindex repo=forged" }),
    })
    assert.equal(bad.status, 400)
    await logLine(api, /^method=POST path=\/internal\/reindex status=400 /)
    assert.equal(api.lines.filter(l => l.includes("reindex repo=")).length, 1)
  })

  test("each request logs method, path with query string, status and duration", async () => {
    const res = await fetch(`${api.url}/items?limit=5&x=y`)
    assert.equal(res.status, 200)
    await logLine(api, /^method=GET path=\/items\?limit=5&x=y status=200 duration_ms=\d+$/)

    const missing = await fetch(`${api.url}/nope?q=1`)
    assert.equal(missing.status, 404)
    await logLine(api, /^method=GET path=\/nope\?q=1 status=404 duration_ms=\d+$/)

    const wrongMethod = await fetch(`${api.url}/healthz`, { method: "DELETE" })
    assert.equal(wrongMethod.status, 405)
    await logLine(api, /^method=DELETE path=\/healthz status=405 duration_ms=\d+$/)
  })
})

describe("start", () => {
  test("waits for Postgres with /healthz 503, then serves 200 without exiting", async () => {
    // Nothing listens on the proxy's port until it opens, the way Postgres comes up after the
    // api on a fresh install.
    const proxy = await pgProxy()
    const api = await spawnApi({ DATABASE_URL: proxy.url })
    const exits: (number | null)[] = []
    api.process.on("exit", code => exits.push(code))
    try {
      const statuses: number[] = []
      const deadline = Date.now() + 10_000
      while (statuses.filter(s => s === 503).length < 3) {
        assert.ok(Date.now() < deadline, `no 503 from a starting api: ${api.lines.join("\n")}`)
        const res = await fetch(`${api.url}/healthz`).catch(() => undefined)
        if (res) statuses.push(res.status)
        await new Promise(resolve => setTimeout(resolve, 200))
      }
      assert.deepEqual(new Set(statuses), new Set([503]))
      assert.equal((await fetch(`${api.url}/items`)).status, 503)

      await proxy.open()
      await waitHealthy(api, 20_000)
      assert.equal((await fetch(`${api.url}/items`)).status, 200)
      const output = api.lines.join("\n")
      assert.ok(
        api.lines.some(l => /^postgres not ready attempt=1: /.test(l)),
        output,
      )
      assert.ok(
        api.lines.some(l => /^postgres ready attempt=\d+$/.test(l)),
        output,
      )
      assert.deepEqual(exits, [], "the api never exits while it waits")
    } finally {
      await stopApi(api)
      proxy.close()
    }
  })

  test("replicas starting together all create the table without a failed attempt", async () => {
    await admin.query("drop table if exists items")
    const apis = await Promise.all(
      Array.from({ length: 6 }, () => spawnApi({ DATABASE_URL: apiUrl.toString() })),
    )
    try {
      await Promise.all(apis.map(api => waitHealthy(api, 20_000)))
      for (const api of apis) {
        assert.deepEqual(
          api.lines.filter(l => l.startsWith("postgres ")),
          ["postgres ready attempt=1"],
        )
      }
    } finally {
      await Promise.all(apis.map(stopApi))
    }
  })
})

describe("hung Postgres", () => {
  test("GET /healthz answers 503 within the 2s timeout", async () => {
    const proxy = await pgProxy()
    await proxy.open()
    const api = await startApi({ DATABASE_URL: proxy.url })
    try {
      proxy.hang()
      const started = Date.now()
      const res = await fetch(`${api.url}/healthz`, { signal: AbortSignal.timeout(6_000) })
      assert.equal(res.status, 503)
      assert.ok(Date.now() - started < 4_000, `took ${Date.now() - started}ms`)
    } finally {
      proxy.close()
      await stopApi(api)
    }
  })
})

describe("bad request targets", () => {
  test("GET // is 400 and the api keeps serving", async () => {
    const api = await startApi({ DATABASE_URL: apiUrl.toString() })
    try {
      for (const target of ["//", "//x:99999/", "/\\"]) {
        const socket = connect(Number(new URL(api.url).port), "127.0.0.1")
        socket.end(`GET ${target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n`)
        let response = ""
        for await (const chunk of socket) response += chunk
        assert.match(response, /^HTTP\/1\.1 400 /, `${target}: ${response}`)
      }
      assert.equal((await fetch(`${api.url}/healthz`)).status, 200)
      assert.equal(api.process.exitCode, null)
    } finally {
      await stopApi(api)
    }
  })
})

describe("config", () => {
  test("LOG_LEVEL=error leaves out the request lines", async () => {
    const api = await startApi({ DATABASE_URL: apiUrl.toString(), LOG_LEVEL: "error" })
    try {
      const res = await fetch(`${api.url}/healthz`)
      assert.equal(res.status, 200)
      await new Promise(resolve => setTimeout(resolve, 200))
      assert.deepEqual(api.lines, [])
    } finally {
      await stopApi(api)
    }
  })

  test("DEFAULT_LOG_LEVEL applies when LOG_LEVEL is unset, and LOG_LEVEL wins over it", async () => {
    const fallback = await startApi({
      DATABASE_URL: apiUrl.toString(),
      DEFAULT_LOG_LEVEL: "error",
    })
    try {
      const res = await fetch(`${fallback.url}/healthz`)
      assert.equal(res.status, 200)
      await new Promise(resolve => setTimeout(resolve, 200))
      assert.deepEqual(fallback.lines, [])
    } finally {
      await stopApi(fallback)
    }

    const override = await startApi({
      DATABASE_URL: apiUrl.toString(),
      DEFAULT_LOG_LEVEL: "error",
      LOG_LEVEL: "info",
    })
    try {
      const res = await fetch(`${override.url}/items`)
      assert.equal(res.status, 200)
      await logLine(override, /^method=GET path=\/items status=200 duration_ms=\d+$/)
    } finally {
      await stopApi(override)
    }
  })

  test("a missing DATABASE_URL or an unknown LOG_LEVEL stops the api at start", async () => {
    for (const env of [{}, { DATABASE_URL: apiUrl.toString(), LOG_LEVEL: "loud" }]) {
      const child = spawn(process.execPath, ["server.ts"], { env, stdio: "ignore" })
      const [code] = await once(child, "exit")
      assert.notEqual(code, 0)
    }
  })
})
