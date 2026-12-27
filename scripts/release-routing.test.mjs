import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { resolve } from "node:path"
import test from "node:test"

const workflow = readFileSync(resolve(process.cwd(), ".github/workflows/release.yml"), "utf8")
const stableWorkflow = readFileSync(
  resolve(process.cwd(), ".github/workflows/release-stable.yml"),
  "utf8",
)

function parseJobs(source) {
  const jobs = new Map()
  const lines = source.split("\n")
  const jobsIndex = lines.indexOf("jobs:")
  assert.notEqual(jobsIndex, -1, "release workflow has jobs")

  let current
  for (const line of lines.slice(jobsIndex + 1)) {
    const job = /^ {2}([a-z0-9_-]+):$/.exec(line)
    if (job) {
      current = { if: "", uses: "" }
      jobs.set(job[1], current)
      continue
    }
    if (!current) continue
    const condition = /^ {4}if: (.+)$/.exec(line)
    if (condition) current.if = condition[1]
    const uses = /^ {4}uses: (.+)$/.exec(line)
    if (uses) current.uses = uses[1]
  }
  return jobs
}

test("stable remains the default release mode", () => {
  assert.match(
    workflow,
    /mode:\n\s+description: Publication channel\n\s+type: choice\n\s+default: stable\n\s+options: \[stable, dev\]/,
  )
})

test("stable publication qualifies and publishes the reviewed workflow tip", () => {
  assert.match(stableWorkflow, /RELEASE_COMMIT=\$\(git rev-parse HEAD\)/)
  assert.doesNotMatch(stableWorkflow, /git rev-list --reverse/)
  assert.match(stableWorkflow, /source_ref: \$\{\{ needs\.resolve\.outputs\.commit \}\}/)
  assert.match(workflow, /RELEASE_COMMIT="\$\{\{ inputs\.source_ref \}\}"/)
  assert.doesNotMatch(workflow, /git rev-list --reverse/)
})

test("dev publication requires an explicit full source commit", () => {
  assert.match(workflow, /source_ref:\n\s+description: Exact 40-character source commit/)
  const reusable = readFileSync(
    resolve(process.cwd(), ".github/workflows/publish-npm-dev.yml"),
    "utf8",
  )
  assert.match(reusable, /\^\[0-9a-f\]\{40\}\$/)
})

test("dev publication passes npm an unambiguous local tarball path", () => {
  const reusable = readFileSync(
    resolve(process.cwd(), ".github/workflows/publish-npm-dev.yml"),
    "utf8",
  )
  assert.match(reusable, /tarball="\$\(realpath "\$1"\)"/)
  assert.match(reusable, /npm publish "\$tarball" --access public --tag dev/)
})

test("dev mode can reach only the reusable npm dev workflow", () => {
  const jobs = parseJobs(workflow)
  assert.equal(jobs.get("publish-npm-dev").if, "inputs.mode == 'dev'")
  assert.equal(jobs.get("publish-npm-dev").uses, "./.github/workflows/publish-npm-dev.yml")

  for (const [name, job] of jobs) {
    if (name === "publish-npm-dev") continue
    assert.match(job.if, /inputs\.mode == 'stable'/, `${name} must be unreachable in dev mode`)
  }
})

test("a publish token reaches only a run that publishes", () => {
  const lines = workflow.split("\n")
  const uses = lines.flatMap((line, at) =>
    /secrets\.(NPM|CRATES_IO)_TOKEN/.test(line) ? [at] : [],
  )
  assert.ok(uses.length > 0)
  for (const at of uses) {
    if (lines[at].includes("inputs.stable_action == 'publish' && secrets.")) continue
    // Otherwise the step, or its whole job, runs only when publishing.
    const step = lines.findLastIndex((line, i) => i < at && /^ {6}- /.test(line))
    const job = lines.findLastIndex((line, i) => i < at && /^ {2}[a-z0-9_-]+:$/.test(line))
    const steps = lines.findIndex((line, i) => i > job && line === "    steps:")
    const conditions = [
      ...lines.slice(job, steps),
      ...lines.slice(Math.max(step, steps), at),
    ].filter(line => /^\s+(- )?if: /.test(line))
    assert.ok(
      conditions.some(line => line.includes("inputs.stable_action == 'publish'")),
      `line ${at + 1} of release.yml gives a publish token to a run that only qualifies`,
    )
  }
})
