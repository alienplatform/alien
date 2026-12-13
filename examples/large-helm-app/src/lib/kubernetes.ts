import { readFileSync } from "node:fs"
import { request } from "node:https"
import { waitFor } from "./service.ts"

const account = (file: string) =>
  readFileSync(`/var/run/secrets/kubernetes.io/serviceaccount/${file}`, "utf8").trim()

export function writeResource(
  method: "PATCH" | "POST",
  api: string,
  resource: string,
  body: string,
) {
  return new Promise<void>((resolve, reject) => {
    const req = request(
      {
        hostname: "kubernetes.default.svc",
        path: `/${api}/namespaces/${account("namespace")}/${resource}`,
        method,
        ca: account("ca.crt"),
        headers: {
          Authorization: `Bearer ${account("token")}`,
          "Content-Type": method === "PATCH" ? "application/merge-patch+json" : "application/json",
        },
      },
      response => {
        response.resume()
        if (response.statusCode === (method === "PATCH" ? 200 : 201)) resolve()
        else reject(new Error(`${method} ${resource} returned ${response.statusCode}`))
      },
    )
    req.on("error", reject)
    req.setTimeout(10000, () => req.destroy(new Error(`${method} ${resource} timed out`)))
    req.end(body)
  })
}

export function submitBatchJob(job: string, write = writeResource) {
  return waitFor("batch job", () => write("POST", "apis/batch/v1", "jobs", job))
}
