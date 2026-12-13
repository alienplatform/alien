import assert from "node:assert/strict"
import { test } from "node:test"
import { submitBatchJob } from "./lib/kubernetes.ts"

test("scheduler retries a temporary batch Job submission failure", async () => {
  const job = JSON.stringify({ metadata: { generateName: "acme-batch-1-" } })
  const attempts: string[][] = []
  await submitBatchJob(job, async (...args) => {
    attempts.push(args)
    if (attempts.length === 1) throw new Error("POST jobs timed out")
  })
  const request = ["POST", "apis/batch/v1", "jobs", job]
  assert.deepEqual(attempts, [request, request])
})
