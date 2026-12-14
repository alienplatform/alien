import amqp from "amqplib"
import { env, envInt, log, waitFor } from "./service.ts"

export type QueueName = "worker" | "indexer"

/** What each routing key carries. */
export interface Messages {
  "document.created": { id: number; text: string }
  "document.embedded": { id: number; embedding: number[]; model: string; answer: string }
  "document.deleted": { id: number }
}
export type RoutingKey = keyof Messages

/** The queues and what they take. Every service declares all of them, so start order is free. */
const QUEUE_BINDINGS: Record<QueueName, RoutingKey[]> = {
  worker: ["document.created"],
  indexer: ["document.embedded", "document.deleted"],
}

/**
 * Derive the RabbitMQ exchange and queue names for an install. Defaults to "acme" when
 * RABBITMQ_PREFIX is unset so local tests keep working; the chart sets
 * "<namespace>-<release>" so installs sharing an external broker and vhost stay isolated.
 */
export function rabbitmqNames(prefix?: string) {
  const raw = prefix ?? process.env.RABBITMQ_PREFIX
  const normalized = (raw ?? "acme").trim() || "acme"
  return {
    exchange: normalized,
    queues: {
      worker: `${normalized}.worker`,
      indexer: `${normalized}.indexer`,
    } satisfies Record<QueueName, string>,
  }
}

export type Consumer = <K extends RoutingKey>(key: K, message: Messages[K]) => Promise<void>

/**
 * One connection to RabbitMQ with a confirm channel. It reconnects by itself when the broker goes
 * away, and resumes consuming; `ready` is false meanwhile, so the readiness probe reports it.
 * The password comes from RABBITMQ_PASSWORD and is never part of a URL.
 */
export class Broker {
  private readonly exchange: string
  private readonly queues: Record<QueueName, string>
  private channel: amqp.ConfirmChannel | undefined
  private connection: amqp.ChannelModel | undefined
  private consumers: { queue: string; handle: Consumer }[] = []
  private closing = false

  constructor(prefix?: string) {
    const names = rabbitmqNames(prefix)
    this.exchange = names.exchange
    this.queues = names.queues
  }

  get ready() {
    return this.channel !== undefined
  }

  async connect() {
    const { connection, channel } = await waitFor("rabbitmq", () => this.open())
    await this.attach(connection, channel)
  }

  async consume(role: QueueName, handle: Consumer) {
    const queue = this.queues[role]
    if (!queue) throw new Error(`unknown queue ${role}`)
    this.consumers.push({ queue, handle })
    if (this.channel) await this.startConsumer(this.channel, queue, handle)
  }

  async publish<K extends RoutingKey>(key: K, message: Messages[K]) {
    const channel = this.channel
    if (!channel) throw new Error("rabbitmq not connected")
    channel.publish(this.exchange, key, Buffer.from(JSON.stringify(message)), {
      persistent: true,
      contentType: "application/json",
    })
    await channel.waitForConfirms()
  }

  async close() {
    this.closing = true
    const connection = this.connection
    this.channel = undefined
    this.connection = undefined
    if (connection) await connection.close()
  }

  private async open() {
    const connection = await amqp.connect({
      hostname: env("RABBITMQ_HOST"),
      port: envInt("RABBITMQ_PORT", 5672),
      username: env("RABBITMQ_USER"),
      password: env("RABBITMQ_PASSWORD"),
      vhost: process.env.RABBITMQ_VHOST ?? "/",
      heartbeat: 15,
    })
    try {
      const channel = await connection.createConfirmChannel()
      await channel.assertExchange(this.exchange, "topic", { durable: true })
      for (const [role, keys] of Object.entries(QUEUE_BINDINGS) as [QueueName, RoutingKey[]][]) {
        const queue = this.queues[role]
        await channel.assertQueue(queue, { durable: true })
        for (const key of keys) await channel.bindQueue(queue, this.exchange, key)
      }
      // One message at a time per consumer: the model is the slow part, and a crash returns one.
      await channel.prefetch(1)
      return { connection, channel }
    } catch (error) {
      await connection.close().catch(() => undefined)
      throw error
    }
  }

  private async attach(connection: amqp.ChannelModel, channel: amqp.ConfirmChannel) {
    connection.on("error", (error: Error) => log("warn", `rabbitmq: ${error.message}`))
    // A channel closes alone on a channel error (an ack the broker refuses): the consumer is gone
    // with it, so close the connection and come back through the reconnect below. When the whole
    // connection closes, amqplib closes its channels first and the connection's close follows.
    channel.on("error", (error: Error) => log("warn", `rabbitmq channel: ${error.message}`))
    channel.on("close", () => {
      if (this.channel === channel) this.channel = undefined
      setImmediate(() => {
        if (this.closing || this.connection !== connection) return
        log("warn", "rabbitmq channel closed; reconnecting")
        connection.close().catch(() => undefined)
      })
    })
    connection.on("close", () => {
      this.channel = undefined
      this.connection = undefined
      if (this.closing) return
      log("warn", "rabbitmq connection closed; reconnecting")
      this.connect().catch((error: unknown) => {
        log("error", (error as Error).message)
        process.exit(1)
      })
    })
    for (const { queue, handle } of this.consumers) {
      await this.startConsumer(channel, queue, handle)
    }
    this.connection = connection
    this.channel = channel
  }

  private async startConsumer(channel: amqp.ConfirmChannel, queue: string, handle: Consumer) {
    await channel.consume(queue, msg => {
      if (!msg) return
      const key = msg.fields.routingKey as RoutingKey
      let body: Messages[RoutingKey]
      try {
        body = JSON.parse(msg.content.toString("utf8"))
      } catch {
        log("error", `${queue}: dropped a message that is not JSON key=${key}`)
        channel.nack(msg, false, false)
        return
      }
      handle(key, body).then(
        () => {
          try {
            channel.ack(msg)
          } catch {
            // The channel closed during the work; RabbitMQ redelivers the message by itself.
            log("warn", `${queue}: key=${key} done, but the channel closed before the ack`)
          }
        },
        (error: unknown) => {
          // Back to the queue after a pause, so a model that is down is not hammered.
          log("warn", `${queue}: key=${key} failed, retrying in 5s: ${(error as Error).message}`)
          setTimeout(() => {
            try {
              channel.nack(msg, false, true)
            } catch {
              // The channel closed meanwhile; RabbitMQ redelivers the unacked message by itself.
            }
          }, 5000)
        },
      )
    })
  }
}
