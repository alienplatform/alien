import { Redis } from "ioredis"
import { env, envInt, waitFor } from "./service.ts"

/**
 * Redis, from REDIS_HOST, REDIS_PORT and REDIS_PASSWORD. After the first connection the client
 * reconnects by itself; `status` is "ready" while it is connected.
 */
export async function connectRedis() {
  const redis = new Redis({
    host: env("REDIS_HOST"),
    port: envInt("REDIS_PORT", 6379),
    password: process.env.REDIS_PASSWORD || undefined,
    lazyConnect: true,
    // Commands fail at once while disconnected, instead of queueing behind the reconnect.
    enableOfflineQueue: false,
    maxRetriesPerRequest: 1,
    connectTimeout: 2000,
    retryStrategy: () => 1000,
  })
  // ioredis logs unhandled errors itself; the reconnect is what matters.
  redis.on("error", () => undefined)
  await waitFor("redis", async () => {
    if (redis.status === "ready") return
    if (redis.status === "wait" || redis.status === "end") await redis.connect()
    else throw new Error(`redis ${redis.status}`)
  })
  return redis
}
