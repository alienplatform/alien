// The scheduler: every SCHEDULER_INTERVAL_SECONDS, one run across all replicas (a lock in Redis)
// sends back to the worker the documents the current embedding model has not embedded, and records
// the run in scheduler_runs.
import { hostname } from "node:os"
import { connectRedis } from "./lib/cache.ts"
import { connectPool, migrate } from "./lib/db.ts"
import { Broker } from "./lib/queue.ts"
import { env, envInt, log, onShutdown, serve, start, waitFor } from "./lib/service.ts"

const INTERVAL_MS = envInt("SCHEDULER_INTERVAL_SECONDS", 60) * 1000
const EMBEDDING_MODEL = env("MODEL_EMBEDDING_MODEL")
const LOCK = "acme:scheduler:lock"
// A queued document younger than this is still with the worker.
const STALE_AFTER = "2 minutes"
const BATCH = 100

const pool = connectPool()
const broker = new Broker()
let redis: Awaited<ReturnType<typeof connectRedis>> | undefined
let timer: NodeJS.Timeout | undefined
let schemaReady = false

async function runOnce() {
  // The lock lives one interval, so a replica that starts mid-interval (a rolling update) waits.
  const owner = `${hostname()}:${process.pid}`
  const taken = await redis?.set(LOCK, owner, "PX", INTERVAL_MS - 500, "NX")
  if (taken !== "OK") {
    log("debug", "scheduler lock held elsewhere")
    return
  }
  const { rows } = await pool.query(
    `select id, text from documents
      where (status = 'queued' and created_at < now() - $1::interval)
         or (status = 'ready' and embedding_model is distinct from $2)
      order by id limit $3`,
    [STALE_AFTER, EMBEDDING_MODEL, BATCH],
  )
  for (const row of rows) {
    await broker.publish("document.created", { id: row.id, text: row.text })
  }
  const run = await pool.query("insert into scheduler_runs (requeued) values ($1) returning id", [
    rows.length,
  ])
  log("info", `scheduler run=${run.rows[0].id} requeued=${rows.length}`)
}

function schedule() {
  timer = setTimeout(() => {
    runOnce()
      .catch((error: unknown) => log("warn", `scheduler run failed: ${(error as Error).message}`))
      .finally(schedule)
  }, INTERVAL_MS)
}

const server = serve("scheduler", {
  health: async () => {
    if (!schemaReady) throw new Error("starting")
    if (!broker.ready) throw new Error("rabbitmq not connected")
    if (redis?.status !== "ready") throw new Error("redis not connected")
  },
})

onShutdown(server, async () => {
  clearTimeout(timer)
  await broker.close()
  redis?.disconnect()
  await pool.end()
})

start(async () => {
  await waitFor("postgres", () => migrate(pool))
  schemaReady = true
  await broker.connect()
  redis = await connectRedis()
  log("info", `scheduler interval_seconds=${INTERVAL_MS / 1000}`)
  schedule()
})
