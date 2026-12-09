// The worker: takes each new document from RabbitMQ, asks the model for its embedding and a
// one-sentence answer, and hands both to the indexer. It touches no database.
import { chat, embed, modelConfig } from "./lib/model.ts"
import { Broker } from "./lib/queue.ts"
import { log, onShutdown, serve, start } from "./lib/service.ts"

const model = modelConfig()
const broker = new Broker()

const server = serve("worker", {
  health: async () => {
    if (!broker.ready) throw new Error("rabbitmq not connected")
  },
})

onShutdown(server, () => broker.close())

start(async () => {
  await broker.connect()
  await broker.consume("acme.worker", async (key, message) => {
    if (key !== "document.created") throw new Error(`unexpected key ${key}`)
    const { id, text } = message as { id: number; text: string }
    log("info", `worker document=${id} calling the model`)
    const started = performance.now()
    const embedding = await embed(model, text)
    const answer = await chat(model, "Say in one short sentence what this document is about.", text)
    await broker.publish("document.embedded", {
      id,
      embedding,
      model: model.embeddingModel,
      answer,
    })
    const ms = Math.round(performance.now() - started)
    log("info", `worker document=${id} embedded dims=${embedding.length} duration_ms=${ms}`)
  })
})
