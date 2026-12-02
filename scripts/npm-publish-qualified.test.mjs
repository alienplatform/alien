import assert from "node:assert/strict"
import { spawnSync } from "node:child_process"
import { createHash } from "node:crypto"
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import test from "node:test"

const script = resolve(process.cwd(), "scripts/npm-publish-qualified.sh")

// A stub `npm` that records `publish` calls and answers `view` from a fixture file.
function setup(registry) {
  const dir = mkdtempSync(join(tmpdir(), "npm-publish-test-"))
  const bin = join(dir, "bin")
  mkdirSync(bin)
  writeFileSync(join(dir, "registry.json"), JSON.stringify(registry))
  writeFileSync(
    join(bin, "npm"),
    `#!/usr/bin/env node
const fs = require("fs")
const [cmd, spec] = process.argv.slice(2)
if (cmd === "--version") { console.log(process.env.STUB_NPM_VERSION || "11.6.0"); process.exit(0) }
if (cmd === "publish") { fs.appendFileSync(${JSON.stringify(join(dir, "calls.log"))}, process.argv.slice(2).join(" ") + "\\n"); process.exit(0) }
if (cmd === "view") {
  const reg = JSON.parse(fs.readFileSync(${JSON.stringify(join(dir, "registry.json"))}, "utf8"))
  const entry = reg[spec]
  if (entry === "error") { console.error("npm error code ECONNRESET"); process.exit(1) }
  if (entry === undefined) { console.error("npm error code E404"); process.exit(1) }
  console.log(entry); process.exit(0)
}
process.exit(1)
`,
  )
  chmodSync(join(bin, "npm"), 0o755)
  return { dir, bin }
}

function tarball(dir, name, version, content = "x") {
  const pkg = join(dir, "pkg", name.replace("/", "-") + version)
  mkdirSync(join(pkg, "package"), { recursive: true })
  writeFileSync(join(pkg, "package", "package.json"), JSON.stringify({ name, version }))
  writeFileSync(join(pkg, "package", "marker"), content)
  const file = join(dir, `${name.replace(/[@/]/g, "")}-${version}.tgz`)
  const result = spawnSync("tar", ["-czf", file, "-C", pkg, "package"])
  assert.equal(result.status, 0)
  return file
}

function integrity(file) {
  return `sha512-${createHash("sha512").update(readFileSync(file)).digest("base64")}`
}

function run({ dir, bin }, args, env = {}) {
  const result = spawnSync("bash", [script, ...args], {
    encoding: "utf8",
    env: { PATH: `${bin}:${process.env.PATH}`, ...env },
  })
  let calls = []
  try {
    calls = readFileSync(join(dir, "calls.log"), "utf8").trim().split("\n")
  } catch {}
  return { ...result, calls }
}

test("publishes unpublished tarballs in the order given, with no npm token", () => {
  const ctx = setup({})
  const a = tarball(ctx.dir, "@alienplatform/core", "1.2.3")
  const b = tarball(ctx.dir, "@alienplatform/sdk", "1.2.3")
  const result = run(ctx, [b, a], { EXPECTED_VERSION: "1.2.3" })
  assert.equal(result.status, 0, result.stderr)
  assert.deepEqual(result.calls, [`publish ${b} --access public`, `publish ${a} --access public`])
})

test("skips a version whose registry integrity matches", () => {
  const ctx = setup({})
  const a = tarball(ctx.dir, "@alienplatform/core", "1.2.3")
  writeFileSync(
    join(ctx.dir, "registry.json"),
    JSON.stringify({ "@alienplatform/core@1.2.3": integrity(a) }),
  )
  const result = run(ctx, [a], { EXPECTED_VERSION: "1.2.3" })
  assert.equal(result.status, 0, result.stderr)
  assert.deepEqual(result.calls, [])
})

test("fails when the published version has different contents", () => {
  const ctx = setup({ "@alienplatform/core@1.2.3": "sha512-other" })
  const a = tarball(ctx.dir, "@alienplatform/core", "1.2.3")
  const result = run(ctx, [a], { EXPECTED_VERSION: "1.2.3" })
  assert.notEqual(result.status, 0)
  assert.match(result.stderr, /different contents/)
  assert.deepEqual(result.calls, [])
})

test("a registry error other than not-found stops the run", () => {
  const ctx = setup({ "@alienplatform/core@1.2.3": "error" })
  const a = tarball(ctx.dir, "@alienplatform/core", "1.2.3")
  const result = run(ctx, [a], { EXPECTED_VERSION: "1.2.3" })
  assert.notEqual(result.status, 0)
  assert.deepEqual(result.calls, [])
})

test("refuses another scope and an unexpected version", () => {
  const ctx = setup({})
  const other = tarball(ctx.dir, "left-pad", "1.2.3")
  assert.notEqual(run(ctx, [other], { EXPECTED_VERSION: "1.2.3" }).status, 0)
  const wrong = tarball(ctx.dir, "@alienplatform/core", "9.9.9")
  const result = run(ctx, [wrong], { EXPECTED_VERSION: "1.2.3" })
  assert.notEqual(result.status, 0)
  assert.deepEqual(result.calls, [])
})

test("dev publishing requires a dev version and passes the tag", () => {
  const ctx = setup({})
  const sha = "a".repeat(40)
  const dev = tarball(ctx.dir, "@alienplatform/core", `1.2.3-dev.${sha}`)
  const env = { EXPECTED_VERSION_PATTERN: "-dev\\.[0-9a-f]{40}$" }
  const ok = run(ctx, ["--tag", "dev", "--dry-run", dev], env)
  assert.equal(ok.status, 0, ok.stderr)
  assert.deepEqual(ok.calls, [`publish ${dev} --access public --tag dev --dry-run`])
  const stable = tarball(ctx.dir, "@alienplatform/sdk", "1.2.3")
  assert.notEqual(run(ctx, ["--tag", "dev", stable], env).status, 0)
})

test("--require-trusted-publishing refuses an npm older than 11.5.1", () => {
  const ctx = setup({})
  const a = tarball(ctx.dir, "@alienplatform/core", "1.2.3")
  const old = run(ctx, ["--require-trusted-publishing", a], {
    EXPECTED_VERSION: "1.2.3",
    STUB_NPM_VERSION: "11.5.0",
  })
  assert.notEqual(old.status, 0)
  assert.deepEqual(old.calls, [])
  const ok = run(ctx, ["--require-trusted-publishing", a], {
    EXPECTED_VERSION: "1.2.3",
    STUB_NPM_VERSION: "11.5.1",
  })
  assert.equal(ok.status, 0, ok.stderr)
})

test("--dir publishes native packages first and rejects an unlisted tarball", () => {
  const ctx = setup({})
  const sha = "b".repeat(40)
  const v = `1.2.3-dev.${sha}`
  const dir = join(ctx.dir, "dev")
  mkdirSync(dir)
  const files = {}
  for (const name of ["core", "bindings", "bindings-linux-x64-gnu", "sdk"]) {
    const built = tarball(ctx.dir, `@alienplatform/${name}`, v)
    files[name] = join(dir, `alienplatform-${name}-${v}.tgz`)
    spawnSync("cp", [built, files[name]])
  }
  const env = { EXPECTED_VERSION_PATTERN: "-dev\\.[0-9a-f]{40}$" }
  const ok = run(ctx, ["--tag", "dev", "--dir", dir], env)
  assert.equal(ok.status, 0, ok.stderr)
  assert.deepEqual(
    ok.calls.map(call => call.split(" ")[1]),
    [files["bindings-linux-x64-gnu"], files.core, files.bindings, files.sdk],
  )

  const stray = tarball(ctx.dir, "@alienplatform/unlisted", v)
  spawnSync("cp", [stray, join(dir, `alienplatform-unlisted-${v}.tgz`)])
  const ctx2 = setup({})
  const bad = run(ctx2, ["--tag", "dev", "--dir", dir], env)
  assert.notEqual(bad.status, 0)
  assert.match(bad.stderr, /never published/)
  assert.deepEqual(bad.calls, [])
})
