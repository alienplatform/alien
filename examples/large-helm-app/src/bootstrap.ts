import { randomBytes } from "node:crypto"
import { readFileSync } from "node:fs"
import { request } from "node:https"

const account = (file: string) =>
  readFileSync(`/var/run/secrets/kubernetes.io/serviceaccount/${file}`, "utf8").trim()
const path = `/api/v1/namespaces/${account("namespace")}/secrets/${process.argv[2]}`
const req = request({
  hostname: "kubernetes.default.svc",
  path,
  method: "PATCH",
  ca: account("ca.crt"),
  headers: {
    Authorization: `Bearer ${account("token")}`,
    "Content-Type": "application/merge-patch+json",
  },
}, response => {
  response.resume()
  if (response.statusCode !== 200) throw new Error(`Bootstrap Secret patch returned ${response.statusCode}`)
})
req.setTimeout(10000, () => req.destroy(new Error("Bootstrap Secret patch timed out")))
req.end(JSON.stringify({ data: { key: randomBytes(32).toString("base64") } }))
