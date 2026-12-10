import { env } from "./service.ts"

/**
 * Any OpenAI-compatible endpoint. MODEL_URL is the base that ends in /v1; MODEL_EMBEDDINGS_URL
 * defaults to it, for providers that serve embeddings from another host. Behind a proxy, Node
 * reads HTTPS_PROXY and NO_PROXY when NODE_USE_ENV_PROXY=1, which the chart sets.
 */
export function modelConfig() {
  const url = env("MODEL_URL").replace(/\/+$/, "")
  return {
    url,
    embeddingsUrl: (process.env.MODEL_EMBEDDINGS_URL || url).replace(/\/+$/, ""),
    chatModel: env("MODEL_CHAT_MODEL"),
    embeddingModel: env("MODEL_EMBEDDING_MODEL"),
    apiKey: process.env.MODEL_API_KEY ?? "",
  }
}

export type ModelConfig = ReturnType<typeof modelConfig>

// A small CPU model answers a short prompt in seconds; this bounds a hung endpoint.
const TIMEOUT_MS = 90_000

async function call(config: ModelConfig, url: string, body: unknown): Promise<unknown> {
  const headers: Record<string, string> = { "content-type": "application/json" }
  if (config.apiKey) headers.authorization = `Bearer ${config.apiKey}`
  const res = await fetch(url, {
    method: "POST",
    headers,
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(TIMEOUT_MS),
  })
  if (!res.ok) {
    throw new Error(
      `model ${new URL(url).pathname} answered ${res.status}: ${(await res.text()).slice(0, 200)}`,
    )
  }
  return res.json()
}

export async function embed(config: ModelConfig, text: string): Promise<number[]> {
  const body = (await call(config, `${config.embeddingsUrl}/embeddings`, {
    model: config.embeddingModel,
    input: text,
  })) as { data?: { embedding?: unknown }[] }
  const embedding = body.data?.[0]?.embedding
  if (!Array.isArray(embedding) || embedding.length === 0 || !embedding.every(Number.isFinite)) {
    throw new Error("model answered embeddings without a vector")
  }
  return embedding as number[]
}

export async function chat(config: ModelConfig, system: string, user: string): Promise<string> {
  const body = (await call(config, `${config.url}/chat/completions`, {
    model: config.chatModel,
    messages: [
      { role: "system", content: system },
      { role: "user", content: user },
    ],
    max_tokens: 96,
    temperature: 0,
  })) as { choices?: { message?: { content?: unknown } }[] }
  const content = body.choices?.[0]?.message?.content
  if (typeof content !== "string" || content.trim() === "") {
    throw new Error("model answered chat without content")
  }
  return content.trim()
}
