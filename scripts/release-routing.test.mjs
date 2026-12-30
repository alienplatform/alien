import assert from "node:assert/strict"
import { readdirSync, readFileSync } from "node:fs"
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
    stableWorkflow,
    /channel:\n\s+description: >-[\s\S]*?type: choice\n\s+default: stable\n\s+options: \[stable, dev\]/,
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
  assert.match(stableWorkflow, /source_ref:\n\s+description: Dev channel only\. Exact 40-character/)
  const reusable = readFileSync(
    resolve(process.cwd(), ".github/workflows/publish-npm-dev.yml"),
    "utf8",
  )
  assert.match(reusable, /\^\[0-9a-f\]\{40\}\$/)
})

test("dev publication passes npm an unambiguous local tarball path", () => {
  const publisher = readFileSync(resolve(process.cwd(), "scripts/npm-publish-qualified.sh"), "utf8")
  assert.match(publisher, /tarball="\$\(realpath "\$1"\)"/)
  assert.match(publisher, /args=\(publish "\$tarball" --access public\)/)
})

test("the dev channel reaches only the npm dev build workflow and its publish job", () => {
  const jobs = parseJobs(stableWorkflow)
  assert.match(jobs.get("publish-npm-dev").if, /inputs\.channel == 'dev'/)
  assert.equal(jobs.get("publish-npm-dev").uses, "./.github/workflows/publish-npm-dev.yml")
  const devPackages = jobs.get("publish-npm-dev-packages")
  assert.match(devPackages.if, /inputs\.channel == 'dev'/)
  assert.match(
    devPackages.if,
    /github\.ref == 'refs\/heads\/main'/,
    "dev publishing runs from main only",
  )
  assert.match(devPackages.if, /!inputs\.dry_run/)

  // Every other job hangs off resolve, which only runs for the stable channel.
  assert.match(jobs.get("resolve").if, /inputs\.channel == 'stable'/)
  for (const [name, job] of jobs) {
    if (
      ["publish-npm-dev", "publish-npm-dev-packages", "check-dev-source", "resolve"].includes(name)
    )
      continue
    assert.match(
      stableWorkflow
        .slice(stableWorkflow.indexOf(`\n  ${name}:\n`))
        .split(/\n {2}[a-z0-9-]+:\n/)[1],
      /needs: \[?resolve/,
      `${name} must be unreachable in the dev channel`,
    )
  }
})

test("release.yml no longer publishes npm packages or accepts the dev channel", () => {
  assert.doesNotMatch(workflow, /publish-npm-dev|options: \[stable, dev\]/)
  for (const [name, job] of parseJobs(workflow)) {
    assert.match(job.if, /inputs\.mode == 'stable'/, `${name} is stable only`)
  }
})

test("no workflow reads an npm token", () => {
  for (const name of readdirSync(resolve(process.cwd(), ".github/workflows"))) {
    const source = readFileSync(resolve(process.cwd(), ".github/workflows", name), "utf8")
    assert.doesNotMatch(source, /NPM_TOKEN|NODE_AUTH_TOKEN|npm whoami/, `${name} uses an npm token`)
  }
})

test("npm publishing is a protected top-level job on a GitHub-hosted runner", () => {
  const publishers = [
    [stableWorkflow, "publish-npm"],
    [stableWorkflow, "publish-npm-dev-packages"],
  ]
  for (const [source, name] of publishers) {
    const job = source.slice(source.indexOf(`\n  ${name}:\n`)).split(/\n {2}[a-z0-9-]+:\n/)[1]
    assert.match(job, /runs-on: ubuntu-24\.04\n/, `${name} runs on a GitHub-hosted runner`)
    assert.match(job, /environment:\n\s+name: npm\n/, `${name} uses the npm environment`)
    assert.match(job, /id-token: write/, `${name} can mint an OIDC token`)
    assert.match(job, /--require-trusted-publishing/, `${name} checks the npm version`)
    for (const use of job.matchAll(/uses: (\S+)/g)) {
      assert.match(use[1], /@[0-9a-f]{40}$/, `${name} pins ${use[1]} to a commit`)
    }
  }
})

test("only the publish jobs get an OIDC grant for npm, and qualification gets no registry secret", () => {
  const dev = readFileSync(resolve(process.cwd(), ".github/workflows/publish-npm-dev.yml"), "utf8")
  assert.doesNotMatch(dev, /id-token: write/)
  const qualification = readFileSync(
    resolve(process.cwd(), ".github/workflows/release-qualification.yml"),
    "utf8",
  )
  assert.doesNotMatch(qualification, /secrets: inherit/)
  assert.doesNotMatch(qualification, /CRATES_IO_TOKEN/)
  const qualify = stableWorkflow.slice(
    stableWorkflow.indexOf("\n  qualify:\n"),
    stableWorkflow.indexOf("\n  # PyPI"),
  )
  assert.doesNotMatch(qualify, /inherit|CRATES_IO_TOKEN/)
})

test("a publish token reaches only a run that publishes", () => {
  const lines = workflow.split("\n")
  const uses = lines.flatMap((line, at) =>
    /secrets\.CRATES_IO_TOKEN/.test(line) ? [at] : [],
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
