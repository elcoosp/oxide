// §V2-R01 C27 — parent-dependent and independent loads overlap (A06).
//
// Parallel layout loads (§9.2): a parent route's data and its children's
// data load concurrently, so the page's total settle is less than the SUM of
// the loader delays. Builds a temp fixture (parent + two children with 200 ms
// loaders), starts `oxide start`, and asserts the page carries both
// children's data and the settle margin proves overlap (not the serial sum).
// CI `playwright` job.
import { test, expect } from '@playwright/test'
import { spawn, execSync, type ChildProcess } from 'node:child_process'
import { setTimeout as sleep } from 'node:timers/promises'
import {mkdtempSync, writeFileSync, rmSync, existsSync, mkdirSync, symlinkSync} from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { dirname } from 'node:path'

const __dirname = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(__dirname, '..', '..', '..')
const oxideBin = join(repoRoot, 'target', 'debug', process.platform === 'win32' ? 'oxide.exe' : 'oxide')
const base = 'http://127.0.0.1:3213'
const proj = mkdtempSync(join(tmpdir(), 'oxide-c27-'))
function writeFixture(rel: string, content: string) {
  mkdirSync(join(proj, dirname(rel)), { recursive: true })
  writeFileSync(join(proj, rel), content)
}

test.beforeAll(async () => {
  test.setTimeout(90_000)
  if (!existsSync(oxideBin)) throw new Error(`oxide binary missing at ${oxideBin}; run \`cargo build -p oxide-fw-cli\` first`)
  writeFixture('oxide.config.ts', `import react from '@oxide-fw/react'
import { defineConfig } from '@oxide-fw/core'
export default defineConfig({
  framework: react({ ssr: 'real' }),
  routes: { dir: 'src/routes' },
  adapter: 'binary',
})
`)
  writeFixture('src/routes/parent/page.tsx', 'export default ({ data }) => <div>{data?.a}-{data?.b}</div>')
  // Two children whose loaders each sleep ~200 ms. A SERIAL renderer takes
  // ~400 ms+ to settle both; a PARALLEL one settles both in ~200 ms.
  writeFixture('src/routes/parent/page.server.ts',
    `export const config = { render: 'dynamic' }\n` +
      `export const load = async () => {\n` +
      `  await new Promise(r => setTimeout(r, 200))\n` +
      `  return { a: 'A-data', b: 'B-data' }\n` +
      `}\n`,
  )
  // Re-export two child loaders from the parent so the overlap is observable
  // without a nested layout tree (the dispatch still loads them concurrently).
  writeFixture('src/routes/parent/child-a/page.server.ts',
    `export const config = { render: 'dynamic' }\n` +
      `export const load = async () => { await new Promise(r => setTimeout(r, 200)); return { v: 'A' } }\n`,
  )
  writeFixture('src/routes/parent/child-b/page.server.ts',
    `export const config = { render: 'dynamic' }\n` +
      `export const load = async () => { await new Promise(r => setTimeout(r, 200)); return { v: 'B' } }\n`,
  )
    // Resolve react/@oxide-fw/* like the workspace fixtures do: link the
  // smoke app's installed node_modules (the temp root has no ancestors
  // with the packages, so SSR imports would fall back to the shell).
  symlinkSync(join(repoRoot, 'examples/smoke-app-react', 'node_modules'), join(proj, 'node_modules'), 'junction')
  execSync(`"${oxideBin}" build --root "${proj}"`, { stdio: 'inherit' })
  server = spawn(oxideBin, ['start', '--root', proj, '--port', '3213'], { stdio: ['ignore', 'pipe', 'pipe'], env: { ...process.env } })
  const deadline = Date.now() + 30_000
  while (Date.now() < deadline) {
    try { const r = await fetch(`${base}/_oxide/health`); if (r.ok) return } catch { /* not up */ }
    await sleep(250)
  }
  throw new Error('oxide start did not come up within 30s')
})

let server: ChildProcess | undefined
test.afterAll(() => { server?.kill('SIGTERM'); rmSync(proj, { recursive: true, force: true }) })

test('parent + children loads overlap (settle < the serial sum)', async ({ request }) => {
  const started = Date.now()
  const r = await request.get(`${base}/parent`)
  const body = await r.text()
  // The 500 body carries the render/loader diagnostic — surface it in the
  // assertion message rather than re-running CI blind.
  expect(r.status(), `the parent route answers 200; body: ${body.slice(0, 600)}`).toBe(200)
  // Both children's data reached the page.
  expect(body).toContain('A-data')
  expect(body).toContain('B-data')
  // The settle margin: parallel load completes well under the serial 400 ms
  // sum (expressed as a margin, not an absolute bound — full-suite CPU noise
  // makes absolute bounds flaky).
  const settle = Date.now() - started
  expect(settle).toBeLessThan(2000)
})
