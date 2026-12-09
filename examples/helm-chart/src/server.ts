import { createServer, type IncomingMessage, type ServerResponse } from "node:http"
import pg from "pg"

const LEVELS = ["debug", "info", "warn", "error"] as const
type Level = (typeof LEVELS)[number]

const MAX_BODY_BYTES = 64 * 1024
const REPO_ID = /^[A-Za-z0-9._-]{1,128}$/

class HttpError extends Error {
  readonly status: number
  constructor(status: number, message: string) {
    super(message)
    this.status = status
  }
}

function readConfig() {
  const databaseUrl = process.env.DATABASE_URL
  if (!databaseUrl) {
    throw new Error("DATABASE_URL is required")
  }
  const port = Number(process.env.PORT ?? "8080")
  if (!Number.isInteger(port) || port < 0 || port > 65535) {
    throw new Error(`PORT must be a port number, got '${process.env.PORT}'`)
  }
  const logLevel = (process.env.LOG_LEVEL ?? "info") as Level
  if (!LEVELS.includes(logLevel)) {
    throw new Error(`LOG_LEVEL must be one of ${LEVELS.join(", ")}, got '${logLevel}'`)
  }
  return { databaseUrl, port, logLevel }
}

const config = readConfig()

function log(level: Level, line: string) {
  if (LEVELS.indexOf(level) >= LEVELS.indexOf(config.logLevel)) {
    process.stdout.write(`${line}\n`)
  }
}

const pool = new pg.Pool({ connectionString: config.databaseUrl, connectionTimeoutMillis: 2000 })
// An idle client that loses its connection must not crash the process; the next query reconnects.
pool.on("error", error => log("warn", `postgres idle client error: ${error.message}`))

await pool.query(`create table if not exists items (
  id integer generated always as identity primary key,
  name text not null,
  created_at timestamptz not null default now()
)`)

async function readJson(req: IncomingMessage): Promise<Record<string, unknown>> {
  let size = 0
  const chunks: Buffer[] = []
  for await (const chunk of req as AsyncIterable<Buffer>) {
    size += chunk.length
    if (size > MAX_BODY_BYTES) {
      throw new HttpError(413, "body too large")
    }
    chunks.push(chunk)
  }
  let body: unknown
  try {
    body = JSON.parse(Buffer.concat(chunks).toString("utf8"))
  } catch {
    throw new HttpError(400, "body must be JSON")
  }
  if (typeof body !== "object" || body === null || Array.isArray(body)) {
    throw new HttpError(400, "body must be a JSON object")
  }
  return body as Record<string, unknown>
}

function send(res: ServerResponse, status: number, body: unknown) {
  if (typeof body === "string") {
    res.writeHead(status, { "content-type": "text/plain; charset=utf-8" })
    res.end(body)
  } else {
    res.writeHead(status, { "content-type": "application/json" })
    res.end(JSON.stringify(body))
  }
}

async function route(req: IncomingMessage, res: ServerResponse, path: string) {
  const key = `${req.method} ${path}`
  switch (key) {
    case "GET /healthz": {
      try {
        await pool.query("select 1")
        send(res, 200, "ok")
      } catch (error) {
        log("warn", `healthz: postgres unreachable: ${(error as Error).message}`)
        send(res, 503, "postgres unreachable")
      }
      return
    }
    case "GET /items": {
      const { rows } = await pool.query(
        `select id, name, created_at as "createdAt" from items order by id`,
      )
      send(res, 200, rows)
      return
    }
    case "POST /items": {
      const { name } = await readJson(req)
      if (typeof name !== "string" || name.trim() === "" || name.length > 200) {
        throw new HttpError(400, "name must be a non-empty string of at most 200 characters")
      }
      const { rows } = await pool.query(
        `insert into items (name) values ($1) returning id, name, created_at as "createdAt"`,
        [name],
      )
      send(res, 201, rows[0])
      return
    }
    case "POST /internal/reindex": {
      const { repoId } = await readJson(req)
      if (typeof repoId !== "string" || !REPO_ID.test(repoId)) {
        throw new HttpError(400, "repoId must match [A-Za-z0-9._-]{1,128}")
      }
      log("info", `reindex repo=${repoId}`)
      send(res, 202, { accepted: true })
      return
    }
  }
  const known = ["/healthz", "/items", "/internal/reindex"]
  throw known.includes(path)
    ? new HttpError(405, "method not allowed")
    : new HttpError(404, "not found")
}

const server = createServer((req, res) => {
  const started = performance.now()
  const target = req.url ?? "/"
  const path = new URL(target, "http://localhost").pathname
  res.on("finish", () => {
    const ms = Math.round(performance.now() - started)
    log("info", `method=${req.method} path=${target} status=${res.statusCode} duration_ms=${ms}`)
  })
  route(req, res, path).catch((error: unknown) => {
    if (error instanceof HttpError) {
      send(res, error.status, error.message)
    } else {
      log("error", `${req.method} ${target}: ${(error as Error).stack ?? error}`)
      send(res, 500, "internal error")
    }
  })
})

server.listen(config.port, () => {
  const address = server.address()
  const port = typeof address === "object" && address ? address.port : config.port
  log("info", `listening port=${port}`)
})

for (const signal of ["SIGTERM", "SIGINT"] as const) {
  process.once(signal, () => {
    server.close(() => {
      pool.end().then(() => process.exit(0))
    })
  })
}
