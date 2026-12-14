// The indexer: writes each embedding the worker made as a pgvector row, and removes deleted
// documents.
import { connectPool, migrate, vectorLiteral } from "./lib/db.ts"
import { Broker, type Messages } from "./lib/queue.ts"
import { log, onShutdown, serve, start, waitFor } from "./lib/service.ts"

const pool = connectPool()
const broker = new Broker()
let schemaReady = false

const server = serve("indexer", {
  health: async () => {
    if (!schemaReady) throw new Error("starting")
    if (!broker.ready) throw new Error("rabbitmq not connected")
    await pool.query("select 1").catch((error: Error) => {
      throw new Error(`postgres unreachable: ${error.message}`)
    })
  },
})

onShutdown(server, async () => {
  await broker.close()
  await pool.end()
})

start(async () => {
  await waitFor("postgres", () => migrate(pool))
  schemaReady = true
  await broker.connect()
  await broker.consume("acme.indexer", async (key, message) => {
    if (key === "document.embedded") {
      const { id, embedding, model, answer } = message as Messages["document.embedded"]
      // A document deleted while the worker had it stays deleted.
      const { rowCount } = await pool.query(
        `update documents
            set embedding = $2::vector, embedding_model = $3, answer = $4,
                status = 'ready', embedded_at = now()
          where id = $1 and status <> 'deleting'`,
        [id, vectorLiteral(embedding), model, answer],
      )
      log("info", `indexer document=${id} stored=${rowCount === 1} dims=${embedding.length}`)
    } else if (key === "document.deleted") {
      const { id } = message as Messages["document.deleted"]
      const { rowCount } = await pool.query("delete from documents where id = $1", [id])
      log("info", `indexer document=${id} deleted=${rowCount === 1}`)
    } else {
      throw new Error(`unexpected key ${key}`)
    }
  })
})
