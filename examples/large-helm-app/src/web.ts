// The web: a small page behind sign-in. Sign-in is OpenID Connect against Dex, which the web also
// serves under /dex, so the browser only ever talks to PUBLIC_URL (a port-forward or the Ingress)
// while the web talks to Dex inside the cluster.
import {
  createHash,
  createPublicKey,
  type JsonWebKey,
  type KeyObject,
  randomBytes,
  verify,
} from "node:crypto"
import { request as httpRequest } from "node:http"
import { connectValkey } from "./lib/cache.ts"
import {
  env,
  HttpError,
  log,
  onShutdown,
  type Request,
  readBody,
  serve,
  start,
} from "./lib/service.ts"

const PUBLIC_URL = env("PUBLIC_URL").replace(/\/+$/, "")
const API_URL = env("API_URL").replace(/\/+$/, "")
const IDENTITY_URL = new URL(env("IDENTITY_URL"))
const CLIENT_ID = env("OIDC_CLIENT_ID")
const CLIENT_SECRET = env("OIDC_CLIENT_SECRET")
const ISSUER = `${PUBLIC_URL}/dex`
const REDIRECT_URI = `${PUBLIC_URL}/callback`
const COOKIE = "acme_session"
// Holds the sign-in's state in the browser that started it: a callback from any other browser (an
// attacker's unused callback URL) is refused, so no one is signed in as someone else.
const LOGIN_COOKIE = "acme_login"
const LOGIN_SECONDS = 600
const SESSION_SECONDS = 8 * 3600
const SECURE = PUBLIC_URL.startsWith("https://")

let valkey: Awaited<ReturnType<typeof connectValkey>> | undefined

function cache() {
  if (valkey?.status !== "ready") throw new HttpError(503, "valkey not connected")
  return valkey
}

function base64url(data: Buffer) {
  return data.toString("base64url")
}

function escapeHtml(text: unknown) {
  return String(text ?? "").replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`)
}

function cookie(req: Request["req"], name: string) {
  for (const part of (req.headers.cookie ?? "").split(";")) {
    const [key, ...value] = part.trim().split("=")
    if (key === name) return value.join("=")
  }
  return undefined
}

/** The web's cookies' attributes; each is cleared with the same ones. */
function webCookie(name: string, value: string, maxAge: number) {
  return `${name}=${value}; HttpOnly; SameSite=Lax; Path=/; Max-Age=${maxAge}${SECURE ? "; Secure" : ""}`
}

/** The request's Cookie header without the web's own cookies. */
function cookiesWithout(header: string | undefined, names: string[]) {
  const kept = (header ?? "")
    .split(";")
    .map(part => part.trim())
    .filter(part => part && !names.includes(part.split("=")[0]))
  return kept.length > 0 ? kept.join("; ") : undefined
}

function redirect(
  res: Request["res"],
  location: string,
  headers: Record<string, string | string[]> = {},
) {
  res.writeHead(302, { location, ...headers })
  res.end()
}

function html(res: Request["res"], status: number, body: string, refresh = false) {
  res.writeHead(status, { "content-type": "text/html; charset=utf-8" })
  res.end(`<!doctype html>
<html><head><meta charset="utf-8"><title>Acme</title>
${refresh ? '<meta http-equiv="refresh" content="3">' : ""}
<style>body{font-family:system-ui,sans-serif;max-width:46rem;margin:2rem auto;padding:0 1rem}
textarea,input[type=text]{width:100%;box-sizing:border-box}td{padding:.25rem .5rem;vertical-align:top}</style>
</head><body>${body}</body></html>`)
}

/** Dex's signing keys by id, fetched inside the cluster; fetched again for a key not seen yet. */
const keys = new Map<string, KeyObject>()

async function signingKey(kid: string) {
  if (!keys.has(kid)) {
    const res = await fetch(new URL("/dex/keys", IDENTITY_URL), {
      signal: AbortSignal.timeout(5000),
    })
    if (!res.ok) throw new Error(`dex keys answered ${res.status}`)
    const { keys: jwks } = (await res.json()) as { keys: JsonWebKey[] }
    for (const jwk of jwks) keys.set(String(jwk.kid), createPublicKey({ key: jwk, format: "jwk" }))
  }
  const key = keys.get(kid)
  if (!key) throw new HttpError(401, "id token signed with an unknown key")
  return key
}

/** Checks the id token's RS256 signature, issuer, audience, expiry and nonce; returns its claims. */
async function verifyIdToken(token: string, nonce: string) {
  const [header, payload, signature] = token.split(".")
  if (!header || !payload || !signature) throw new HttpError(401, "malformed id token")
  const { alg, kid } = JSON.parse(Buffer.from(header, "base64url").toString("utf8"))
  if (alg !== "RS256") throw new HttpError(401, `id token alg ${alg} not accepted`)
  const valid = verify(
    "RSA-SHA256",
    Buffer.from(`${header}.${payload}`),
    await signingKey(kid),
    Buffer.from(signature, "base64url"),
  )
  if (!valid) throw new HttpError(401, "id token signature does not verify")
  const claims = JSON.parse(Buffer.from(payload, "base64url").toString("utf8"))
  const audience = Array.isArray(claims.aud) ? claims.aud : [claims.aud]
  if (claims.iss !== ISSUER) throw new HttpError(401, "id token from another issuer")
  if (!audience.includes(CLIENT_ID)) throw new HttpError(401, "id token for another client")
  if (typeof claims.exp !== "number" || claims.exp * 1000 < Date.now()) {
    throw new HttpError(401, "id token expired")
  }
  if (claims.nonce !== nonce) throw new HttpError(401, "id token nonce does not match")
  return claims as { email?: string; name?: string; sub: string }
}

async function login(res: Request["res"]) {
  const state = base64url(randomBytes(16))
  const nonce = base64url(randomBytes(16))
  const verifier = base64url(randomBytes(32))
  await cache().set(`acme:login:${state}`, JSON.stringify({ nonce, verifier }), "EX", LOGIN_SECONDS)
  const auth = new URL(`${ISSUER}/auth`)
  auth.search = new URLSearchParams({
    client_id: CLIENT_ID,
    redirect_uri: REDIRECT_URI,
    response_type: "code",
    scope: "openid email profile",
    state,
    nonce,
    code_challenge: base64url(createHash("sha256").update(verifier).digest()),
    code_challenge_method: "S256",
  }).toString()
  redirect(res, auth.toString(), { "set-cookie": webCookie(LOGIN_COOKIE, state, LOGIN_SECONDS) })
}

async function callback({ req, res, url }: Request) {
  const code = url.searchParams.get("code")
  const state = url.searchParams.get("state")
  if (!code || !state) throw new HttpError(400, "code and state are required")
  if (cookie(req, LOGIN_COOKIE) !== state) {
    res.setHeader("set-cookie", webCookie(LOGIN_COOKIE, "", 0))
    throw new HttpError(400, "this sign-in was not started in this browser; start again at /")
  }
  const saved = await cache().getdel(`acme:login:${state}`)
  if (!saved) throw new HttpError(400, "unknown or expired sign-in; start again at /")
  const { nonce, verifier } = JSON.parse(saved)
  const tokenRes = await fetch(new URL("/dex/token", IDENTITY_URL), {
    method: "POST",
    headers: {
      "content-type": "application/x-www-form-urlencoded",
      authorization: `Basic ${Buffer.from(`${encodeURIComponent(CLIENT_ID)}:${encodeURIComponent(CLIENT_SECRET)}`).toString("base64")}`,
    },
    body: new URLSearchParams({
      grant_type: "authorization_code",
      code,
      redirect_uri: REDIRECT_URI,
      code_verifier: verifier,
    }),
    signal: AbortSignal.timeout(5000),
  })
  if (!tokenRes.ok) throw new HttpError(401, `dex refused the code: ${tokenRes.status}`)
  const { id_token: idToken } = (await tokenRes.json()) as { id_token?: string }
  if (!idToken) throw new HttpError(401, "dex answered without an id token")
  const claims = await verifyIdToken(idToken, nonce)
  const session = base64url(randomBytes(32))
  const user = claims.email ?? claims.name ?? claims.sub
  await cache().set(`acme:session:${session}`, JSON.stringify({ user }), "EX", SESSION_SECONDS)
  log("info", `web signed in user=${JSON.stringify(user)}`)
  redirect(res, "/", {
    "set-cookie": [webCookie(COOKIE, session, SESSION_SECONDS), webCookie(LOGIN_COOKIE, "", 0)],
  })
}

async function signedInUser(req: Request["req"]) {
  const session = cookie(req, COOKIE)
  if (!session || !/^[A-Za-z0-9_-]{43}$/.test(session)) return undefined
  const saved = await cache().get(`acme:session:${session}`)
  return saved ? (JSON.parse(saved).user as string) : undefined
}

async function api(path: string, init?: { method: string; body: unknown }) {
  const res = await fetch(`${API_URL}${path}`, {
    method: init?.method ?? "GET",
    headers: init ? { "content-type": "application/json" } : undefined,
    body: init ? JSON.stringify(init.body) : undefined,
    signal: AbortSignal.timeout(100_000),
  })
  if (!res.ok) throw new HttpError(502, `api ${path} answered ${res.status}: ${await res.text()}`)
  return res.json()
}

interface DocumentRow {
  id: number
  text: string
  status: string
  answer: string | null
}

async function page(user: string, extra: string, query = "") {
  const documents = (await api("/documents")) as DocumentRow[]
  const rows = documents
    .map(
      d => `<tr id="document-${d.id}"><td>${d.id}</td><td>${escapeHtml(d.text.slice(0, 120))}</td>
<td class="status">${escapeHtml(d.status)}</td><td class="answer">${escapeHtml(d.answer ?? "")}</td></tr>`,
    )
    .join("\n")
  const body = `<p>Signed in as <b id="user">${escapeHtml(user)}</b>.
<form method="post" action="/logout" style="display:inline"><button>Sign out</button></form></p>
<h1>Acme documents</h1>
<form method="post" action="/documents"><textarea name="text" rows="3" required></textarea>
<button>Add document</button></form>
<table><tr><th>#</th><th>Text</th><th>Status</th><th>The model's answer</th></tr>
${rows}</table>
<h2>Search</h2>
<form method="get" action="/"><input type="text" name="q" value="${escapeHtml(query)}"><button>Search</button></form>
<h2>Ask</h2>
<form method="post" action="/ask"><input type="text" name="question" required><button>Ask</button></form>
${extra}`
  return { body, refresh: documents.some(d => d.status === "queued") }
}

async function form(req: Request["req"]) {
  return new URLSearchParams(await readBody(req))
}

/** Serves /dex/* from Dex inside the cluster, unchanged but for the web's own cookies. */
function proxyToDex({ req, res, url }: Request) {
  const headers = { ...req.headers, host: IDENTITY_URL.host }
  const cookies = cookiesWithout(req.headers.cookie, [COOKIE, LOGIN_COOKIE])
  if (cookies) headers.cookie = cookies
  else delete headers.cookie
  return new Promise<void>((resolve, reject) => {
    const upstream = httpRequest(
      {
        hostname: IDENTITY_URL.hostname,
        port: IDENTITY_URL.port || 80,
        method: req.method,
        path: url.pathname + url.search,
        headers,
        timeout: 10_000,
      },
      upstreamRes => {
        res.writeHead(upstreamRes.statusCode ?? 502, upstreamRes.headers)
        upstreamRes.pipe(res)
        upstreamRes.on("end", resolve)
        upstreamRes.on("error", reject)
      },
    )
    upstream.on("timeout", () => upstream.destroy(new HttpError(504, "dex timed out")))
    upstream.on("error", error =>
      reject(error instanceof HttpError ? error : new HttpError(502, `dex: ${error.message}`)),
    )
    req.pipe(upstream)
  })
}

async function handle(request: Request) {
  const { req, res, method, url } = request
  if (url.pathname === "/dex" || url.pathname.startsWith("/dex/")) return proxyToDex(request)
  if (url.pathname === "/callback" && method === "GET") return callback(request)
  if (url.pathname === "/login" && method === "GET") return login(res)

  const user = await signedInUser(req)
  if (!user) {
    if (method === "GET") return redirect(res, "/login")
    throw new HttpError(401, "sign in first")
  }
  if (url.pathname === "/" && method === "GET") {
    const q = url.searchParams.get("q")?.trim() ?? ""
    let extra = ""
    if (q) {
      const matches = (await api(`/search?q=${encodeURIComponent(q)}`)) as DocumentRow[]
      extra = `<h2>Results for “${escapeHtml(q)}”</h2><ol id="results">${matches
        .map(m => `<li>#${m.id}: ${escapeHtml(m.text.slice(0, 120))}</li>`)
        .join("")}</ol>`
    }
    const { body, refresh } = await page(user, extra, q)
    return html(res, 200, body, refresh)
  }
  if (url.pathname === "/documents" && method === "POST") {
    const text = (await form(req)).get("text") ?? ""
    await api("/documents", { method: "POST", body: { text } })
    return redirect(res, "/")
  }
  if (url.pathname === "/ask" && method === "POST") {
    const question = (await form(req)).get("question") ?? ""
    const { answer, sources } = (await api("/ask", { method: "POST", body: { question } })) as {
      answer: string
      sources: number[]
    }
    const { body } = await page(
      user,
      `<h2>${escapeHtml(question)}</h2><p id="answer">${escapeHtml(answer)}</p><p>From documents ${escapeHtml(sources.join(", "))}</p>`,
    )
    return html(res, 200, body)
  }
  if (url.pathname === "/logout" && method === "POST") {
    const session = cookie(req, COOKIE)
    if (session) await cache().del(`acme:session:${session}`)
    return redirect(res, "/login", { "set-cookie": webCookie(COOKIE, "", 0) })
  }
  throw new HttpError(404, "not found")
}

const server = serve("web", {
  health: async () => {
    if (valkey?.status !== "ready") throw new Error("valkey not connected")
  },
  handle,
})

onShutdown(server, async () => {
  valkey?.disconnect()
})

start(async () => {
  valkey = await connectValkey()
})
