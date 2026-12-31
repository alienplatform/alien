import { randomBytes } from "node:crypto"
import { writeResource } from "./lib/kubernetes.ts"

const data = {
  key: randomBytes(32).toString("base64"),
  revision: Buffer.from(process.argv[3]).toString("base64"),
}
await writeResource("PATCH", "api/v1", `secrets/${process.argv[2]}`, JSON.stringify({ data }))
