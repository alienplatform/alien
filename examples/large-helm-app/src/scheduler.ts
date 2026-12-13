// The scheduler: every SCHEDULER_INTERVAL_SECONDS, one run across all replicas (a lock in Valkey)
// sends back to the worker the documents the current embedding model has not embedded, sends back
// to the indexer the deletes that did not finish, and records the run in scheduler_runs.
import { hostname } from "node:os"
import { connectValkey } from "./lib/cache.ts"
import { connectPool, migrate } from "./lib/db.ts"
import { writeResource } from "./lib/kubernetes.ts"
import { Broker } from "./lib/queue.ts"
import { env, envInt, log, onShutdown, serve, start, waitFor } from "./lib/service.ts"

const INTERVAL_MS = envInt("SCHEDULER_INTERVAL_SECONDS", 60) * 1000
const EMBEDDING_MODEL = env("MODEL_EMBEDDING_MODEL")
const LOCK = "acme:scheduler:lock"
// A document sent less than this long ago (or created, or deleted, if never sent again) is still
// on its way: a run does not send it again, so a slow or down model does not fill the queue.
const RESEND_AFTER = "2 minutes"
const BATCH = 100

const pool = connectPool()
const broker = new Broker()
let valkey: Awaited<ReturnType<typeof connectValkey>> | undefined
let timer: NodeJS.Timeout | undefined
let schemaReady = false

async function runOnce() {
  // The lock lives one interval, so a replica that starts mid-interval (a rolling update) waits.
  const owner = `${hostname()}:${process.pid}`
  const taken = await valkey?.set(LOCK, owner, "PX", INTERVAL_MS - 500, "NX")
  if (taken !== "OK") {
    log("debug", "scheduler lock held elsewhere")
    return
  }
  // Picked and stamped in one statement, so each document is sent at most once per RESEND_AFTER,
  // even when a run fails half-way.
  const { rows } = await pool.query(
    `update documents set requeued_at = now()
      where id in (
        select id from documents
         where (status in ('queued', 'deleting')
                or (status = 'ready' and embedding_model is distinct from $2))
           and coalesce(requeued_at, created_at) < now() - $1::interval
         order by id limit $3)
      returning id, text, status`,
    [RESEND_AFTER, EMBEDDING_MODEL, BATCH],
  )
  for (const row of rows) {
    if (row.status === "deleting") await broker.publish("document.deleted", { id: row.id })
    else await broker.publish("document.created", { id: row.id, text: row.text })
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
    if (valkey?.status !== "ready") throw new Error("valkey not connected")
  },
})

onShutdown(server, async () => {
  clearTimeout(timer)
  await broker.close()
  valkey?.disconnect()
  await pool.end()
})

start(async () => {
  await waitFor("postgres", () => migrate(pool))
  // Batch schedulers launch short-lived workers outside the Helm release.
  if (process.env.BATCH_JOB)
    await writeResource("POST", "apis/batch/v1", "jobs", process.env.BATCH_JOB)
  schemaReady = true
  await broker.connect()
  valkey = await connectValkey()
  log("info", `scheduler interval_seconds=${INTERVAL_MS / 1000}`)
  schedule()
})
