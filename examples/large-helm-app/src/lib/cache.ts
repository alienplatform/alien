import { Redis } from "ioredis"
import { env, envInt, waitFor } from "./service.ts"

/**
 * Valkey (the Redis protocol, through ioredis), from VALKEY_HOST, VALKEY_PORT and VALKEY_PASSWORD.
 * Every key starts with VALKEY_KEY_PREFIX (the chart sets "<namespace>/<release>:"), so installs
 * that share one Valkey share no sessions and no scheduler lock. After the first connection the
 * client reconnects by itself; `status` is "ready" while it is connected.
 */
export async function connectValkey() {
  const valkey = new Redis({
    host: env("VALKEY_HOST"),
    port: envInt("VALKEY_PORT", 6379),
    password: process.env.VALKEY_PASSWORD || undefined,
    keyPrefix: env("VALKEY_KEY_PREFIX"),
    lazyConnect: true,
    // Commands fail at once while disconnected, instead of queueing behind the reconnect.
    enableOfflineQueue: false,
    maxRetriesPerRequest: 1,
    connectTimeout: 2000,
    retryStrategy: () => 1000,
  })
  // ioredis logs unhandled errors itself; the reconnect is what matters.
  valkey.on("error", () => undefined)
  await waitFor("valkey", async () => {
    if (valkey.status === "ready") return
    if (valkey.status === "wait" || valkey.status === "end") await valkey.connect()
    else throw new Error(`valkey ${valkey.status}`)
  })
  return valkey
}
