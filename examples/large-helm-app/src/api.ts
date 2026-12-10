// The api: stores documents, hands them to the worker through RabbitMQ, and answers searches and
// questions from the pgvector rows the indexer writes.
import { connectPool, migrate, vectorLiteral } from "./lib/db.ts"
import { chat, embed, modelConfig } from "./lib/model.ts"
import { Broker, type Messages, type RoutingKey } from "./lib/queue.ts"
import { HttpError, log, onShutdown, readJson, send, serve, start, waitFor } from "./lib/service.ts"

const MAX_TEXT = 4000
const model = modelConfig()
const pool = connectPool()
const broker = new Broker()
let schemaReady = false

const DOCUMENT_COLUMNS = `id, text, status, answer, created_at as "createdAt", embedded_at as "embeddedAt"`

function documentId(segment: string) {
  const id = Number(segment)
  if (!Number.isInteger(id) || id <= 0) throw new HttpError(404, "not found")
  return id
}

function nonEmpty(value: unknown, name: string) {
  if (typeof value !== "string" || value.trim() === "" || value.length > MAX_TEXT) {
    throw new HttpError(400, `${name} must be a non-empty string of at most ${MAX_TEXT} characters`)
  }
  return value
}

/**
 * Publishes, or answers 503: the row is written, and the scheduler sends it again after its resend
 * timeout, so the client need not repeat the request.
 */
async function publish<K extends RoutingKey>(key: K, message: Messages[K]) {
  try {
    await broker.publish(key, message)
  } catch (error) {
    log("warn", `api ${key} id=${message.id} not published: ${(error as Error).message}`)
    throw new HttpError(503, `rabbitmq: ${(error as Error).message}; the scheduler sends it again`)
  }
}

/** The closest documents to `text` that the current embedding model has embedded. */
async function nearest(text: string, limit: number) {
  const vector = await embed(model, text)
  const { rows } = await pool.query(
    `select id, text, answer, embedding <=> $1::vector as distance
       from documents
      where status = 'ready' and embedding_model = $2 and vector_dims(embedding) = $3
      order by distance
      limit $4`,
    [vectorLiteral(vector), model.embeddingModel, vector.length, limit],
  )
  return rows as { id: number; text: string; answer: string; distance: number }[]
}

const server = serve("api", {
  health: async () => {
    if (!schemaReady) throw new Error("starting")
    if (!broker.ready) throw new Error("rabbitmq not connected")
    await pool.query("select 1").catch((error: Error) => {
      throw new Error(`postgres unreachable: ${error.message}`)
    })
  },
  handle: async ({ req, res, method, url }) => {
    if (!schemaReady || !broker.ready) throw new HttpError(503, "starting")
    const [, first, second, extra] = url.pathname.split("/")
    if (first === "documents" && second === undefined) {
      if (method === "GET") {
        const { rows } = await pool.query(`select ${DOCUMENT_COLUMNS} from documents order by id`)
        send(res, 200, rows)
        return
      }
      if (method === "POST") {
        const text = nonEmpty((await readJson(req)).text, "text")
        const { rows } = await pool.query(
          `insert into documents (text) values ($1) returning ${DOCUMENT_COLUMNS}`,
          [text],
        )
        const document = rows[0]
        await publish("document.created", { id: document.id, text })
        log("info", `api document=${document.id} queued`)
        send(res, 201, document)
        return
      }
      throw new HttpError(405, "method not allowed")
    }
    if (first === "documents" && second !== undefined && extra === undefined) {
      const id = documentId(second)
      if (method === "GET") {
        const { rows } = await pool.query(
          `select ${DOCUMENT_COLUMNS} from documents where id = $1`,
          [id],
        )
        if (rows.length === 0) throw new HttpError(404, "not found")
        send(res, 200, rows[0])
        return
      }
      if (method === "DELETE") {
        const { rowCount } = await pool.query(
          "update documents set status = 'deleting', requeued_at = now() where id = $1",
          [id],
        )
        if (rowCount === 0) throw new HttpError(404, "not found")
        await publish("document.deleted", { id })
        send(res, 202, { id, status: "deleting" })
        return
      }
      throw new HttpError(405, "method not allowed")
    }
    if (url.pathname === "/search") {
      if (method !== "GET") throw new HttpError(405, "method not allowed")
      const q = nonEmpty(url.searchParams.get("q") ?? "", "q")
      const matches = await nearest(q, 5)
      send(res, 200, matches)
      return
    }
    if (url.pathname === "/ask") {
      if (method !== "POST") throw new HttpError(405, "method not allowed")
      const question = nonEmpty((await readJson(req)).question, "question")
      const sources = await nearest(question, 3)
      const context = sources.map(s => `- ${s.text}`).join("\n")
      const answer = await chat(
        model,
        `Answer the question in one or two sentences, using only these documents:\n${context}`,
        question,
      )
      send(res, 200, { answer, sources: sources.map(s => s.id) })
      return
    }
    throw new HttpError(404, "not found")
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
})
