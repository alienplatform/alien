import assert from "node:assert/strict"
import { type ChildProcess, spawn } from "node:child_process"
import { once } from "node:events"
import { createServer } from "node:net"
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

async function startApi(env: Record<string, string>): Promise<Api> {
  const port = await freePort()
  const child = spawn(process.execPath, ["server.ts"], {
    env: { PATH: process.env.PATH ?? "", PORT: String(port), ...env },
    stdio: ["ignore", "pipe", "inherit"],
  })
  const lines: string[] = []
  let partial = ""
  child.stdout?.on("data", (chunk: Buffer) => {
    const parts = (partial + chunk.toString("utf8")).split("\n")
    partial = parts.pop() ?? ""
    lines.push(...parts)
  })
  const url = `http://127.0.0.1:${port}`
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
  return { url, lines, process: child }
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

const admin = new pg.Client({ connectionString: ADMIN_URL })
const apiRole = `api_${process.pid}`
const apiUrl = new URL(ADMIN_URL)
apiUrl.username = apiRole
apiUrl.password = "api-password"

before(async () => {
  await admin.connect()
  await admin.query("drop table if exists items")
  await admin.query(`create role ${apiRole} login password 'api-password'`)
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

  test("a missing DATABASE_URL or an unknown LOG_LEVEL stops the api at start", async () => {
    for (const env of [{}, { DATABASE_URL: apiUrl.toString(), LOG_LEVEL: "loud" }]) {
      const child = spawn(process.execPath, ["server.ts"], { env, stdio: "ignore" })
      const [code] = await once(child, "exit")
      assert.notEqual(code, 0)
    }
  })
})
