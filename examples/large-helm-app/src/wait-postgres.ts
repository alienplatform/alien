import { connectPool } from "./lib/db.ts"
import { waitFor } from "./lib/service.ts"

const pool = connectPool()
await waitFor("postgres", () => pool.query("select 1"))
await pool.end()
