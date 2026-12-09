import { createServer, type IncomingMessage, type ServerResponse } from "node:http"

const LEVELS = ["debug", "info", "warn", "error"] as const
type Level = (typeof LEVELS)[number]

const MAX_BODY_BYTES = 64 * 1024

export class HttpError extends Error {
  readonly status: number
  constructor(status: number, message: string) {
    super(message)
    this.status = status
  }
}

export function env(name: string): string {
  const value = process.env[name]
  if (!value) {
    throw new Error(`${name} is required`)
  }
  return value
}

export function envInt(name: string, fallback: number): number {
  const raw = process.env[name] ?? String(fallback)
  const value = Number(raw)
  if (!Number.isInteger(value) || value < 0) {
    throw new Error(`${name} must be a whole number, got '${raw}'`)
  }
  return value
}

const logLevel = (process.env.LOG_LEVEL ?? "info") as Level
if (!LEVELS.includes(logLevel)) {
  throw new Error(`LOG_LEVEL must be one of ${LEVELS.join(", ")}, got '${logLevel}'`)
}

export function log(level: Level, line: string) {
  if (LEVELS.indexOf(level) >= LEVELS.indexOf(logLevel)) {
    process.stdout.write(`${line}\n`)
  }
}

export function sleep(ms: number) {
  return new Promise(resolve => setTimeout(resolve, ms))
}

// A dependency often starts after the service on a fresh install. The service waits for it instead
// of exiting, so Kubernetes never sees a restart; readiness stays 503 until every dependency is up.
const STARTUP_DEADLINE_MS = envInt("STARTUP_DEADLINE_SECONDS", 300) * 1000

export async function waitFor<T>(name: string, attempt: () => Promise<T>): Promise<T> {
  const deadline = Date.now() + STARTUP_DEADLINE_MS
  for (let n = 1, delay = 500; ; n++, delay = Math.min(delay * 2, 5000)) {
    try {
      const value = await attempt()
      log("info", `${name} ready attempt=${n}`)
      return value
    } catch (error) {
      log("warn", `${name} not ready attempt=${n}: ${(error as Error).message}`)
      if (Date.now() + delay > deadline) {
        throw new Error(`${name} not ready after ${STARTUP_DEADLINE_MS / 1000}s`)
      }
      await sleep(delay)
    }
  }
}

export async function readJson(req: IncomingMessage): Promise<Record<string, unknown>> {
  const body = await readBody(req)
  let parsed: unknown
  try {
    parsed = JSON.parse(body)
  } catch {
    throw new HttpError(400, "body must be JSON")
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new HttpError(400, "body must be a JSON object")
  }
  return parsed as Record<string, unknown>
}

export async function readBody(req: IncomingMessage): Promise<string> {
  let size = 0
  const chunks: Buffer[] = []
  for await (const chunk of req as AsyncIterable<Buffer>) {
    size += chunk.length
    if (size > MAX_BODY_BYTES) {
      throw new HttpError(413, "body too large")
    }
    chunks.push(chunk)
  }
  return Buffer.concat(chunks).toString("utf8")
}

export function send(res: ServerResponse, status: number, body: unknown) {
  if (typeof body === "string") {
    res.writeHead(status, { "content-type": "text/plain; charset=utf-8" })
    res.end(body)
  } else {
    res.writeHead(status, { "content-type": "application/json" })
    res.end(JSON.stringify(body))
  }
}

export interface Request {
  req: IncomingMessage
  res: ServerResponse
  method: string
  url: URL
}

export type Handler = (request: Request) => Promise<void>

export interface ServiceOptions {
  /** Answers 200 on GET /healthz when it resolves, 503 with its message when it throws. */
  health: () => Promise<void>
  /** Every other request; it throws HttpError for a 4xx. */
  handle?: Handler
}

/**
 * The HTTP side every service shares: GET /healthz for the readiness probe, one log line per
 * request, and errors mapped to status codes.
 */
export function serve(name: string, options: ServiceOptions) {
  const port = envInt("PORT", 8080)
  const server = createServer((req, res) => {
    const started = performance.now()
    const target = req.url ?? "/"
    res.on("finish", () => {
      const ms = Math.round(performance.now() - started)
      log("info", `method=${req.method} path=${target} status=${res.statusCode} duration_ms=${ms}`)
    })
    route(req, res, target, options).catch((error: unknown) => {
      if (res.headersSent) {
        log("error", `${req.method} ${target}: ${(error as Error).stack ?? error}`)
        res.destroy()
      } else if (error instanceof HttpError) {
        send(res, error.status, error.message)
      } else {
        log("error", `${req.method} ${target}: ${(error as Error).stack ?? error}`)
        send(res, 500, "internal error")
      }
    })
  })
  server.listen(port, () => {
    const address = server.address()
    const bound = typeof address === "object" && address ? address.port : port
    log("info", `${name} listening port=${bound}`)
  })
  return server
}

async function route(req: IncomingMessage, res: ServerResponse, target: string, options: ServiceOptions) {
  let url: URL
  try {
    url = new URL(target, "http://localhost")
  } catch {
    throw new HttpError(400, "bad request target")
  }
  const method = req.method ?? "GET"
  if (url.pathname === "/healthz") {
    if (method !== "GET") throw new HttpError(405, "method not allowed")
    try {
      await options.health()
      send(res, 200, "ok")
    } catch (error) {
      send(res, 503, (error as Error).message)
    }
    return
  }
  if (!options.handle) throw new HttpError(404, "not found")
  await options.handle({ req, res, method, url })
}

/** Stops the HTTP server, then runs `close` and exits 0, on SIGTERM and SIGINT. */
export function onShutdown(server: ReturnType<typeof serve>, close: () => Promise<void>) {
  for (const signal of ["SIGTERM", "SIGINT"] as const) {
    process.once(signal, () => {
      server.close()
      server.closeAllConnections()
      close().then(
        () => process.exit(0),
        (error: unknown) => {
          log("error", `shutdown: ${(error as Error).message}`)
          process.exit(1)
        },
      )
    })
  }
}

/** Runs the service's start; a dependency still missing after the deadline stops the process. */
export function start(run: () => Promise<void>) {
  run().catch((error: unknown) => {
    log("error", (error as Error).message)
    process.exit(1)
  })
}
