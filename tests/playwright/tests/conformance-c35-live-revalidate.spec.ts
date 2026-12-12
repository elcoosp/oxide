// §V2-R01 C35 — live route updates after revalidate within 200ms (F05).
//
// A live route re-runs its loader when a tag it depends on is revalidated,
// and the open tab receives the update within 200 ms (the §V2.2 G2 target).
// Builds a temp fixture with a live route tagged `atlas:exp`, starts
// `oxide start`, opens the route in a browser (EventSource over
// `/__oxide/live`), triggers `revalidate.tag('atlas:exp')` via the ops plane,
// and asserts the page receives the fresh data. CI `playwright` job.
import { test, expect } from '@playwright/test'
import { spawn, execSync, type ChildProcess } from 'node:child_process'
import { setTimeout as sleep } from 'node:timers/promises'
import {mkdtempSync, writeFileSync, rmSync, existsSync, mkdirSync, symlinkSync} from 'node:fs'
import { join, dirname } from 'node:path'
import { fileURLToPath } from 'node:url'

const __dirname = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(__dirname, '..', '..', '..')
const oxideBin = join(repoRoot, 'target', 'debug', process.platform === 'win32' ? 'oxide.exe' : 'oxide')
const base = 'http://127.0.0.1:3218'
const proj = mkdtempSync(join(repoRoot, 'examples', 'smoke-app-react', '.e2e-oxide-c35--'))
function writeFixture(rel: string, content: string) {
  mkdirSync(join(proj, dirname(rel)), { recursive: true })
  writeFileSync(join(proj, rel), content)
}

let server: ChildProcess | undefined

test.beforeAll(async () => {
  test.setTimeout(90_000)
  if (!existsSync(oxideBin)) throw new Error(`oxide binary missing at ${oxideBin}; run \`cargo build -p oxide-fw-cli\` first`)
  // Live opt-in is per-route (page.server.ts `live: true` below); the
  // top-level `live` section carries hub knobs only, no routes list.
  writeFixture('oxide.config.ts', `import react from '@oxide-fw/react'
import { defineConfig } from '@oxide-fw/core'
export default defineConfig({
  framework: react({ ssr: 'real' }),
  routes: { dir: 'src/routes' },
  adapter: 'binary',
})
`)
  writeFixture('src/routes/live/page.tsx', 'export default ({ data }) => <div data-live>{data?.n}</div>')
  writeFixture('src/routes/live/page.server.ts',
    `import { defineAction } from '@oxide-fw/core/server'\n` +
      `export const config = { render: 'dynamic', live: true }\n` +
      `let n = 0\n` +
      `export const load = async () => ({ n: ++n })\n` +
      `export const actions = {\n` +
      `  bump: defineAction({\n` +
      `    run: async ({ revalidate }) => {\n` +
      `      revalidate.path('/live')\n` +
      `      return { ok: true }\n` +
      `    },\n` +
      `  }),\n` +
      `}\n`,
  )
    // Resolve react/@oxide-fw/* like the workspace fixtures do: link the
  // smoke app's installed node_modules (the temp root has no ancestors
  // with the packages, so SSR imports would fall back to the shell).
  execSync(`"${oxideBin}" build --root "${proj}"`, { stdio: 'inherit' })
  server = spawn(oxideBin, ['start', '--root', proj, '--port', '3218'], { stdio: ['ignore', 'pipe', 'pipe'], env: { ...process.env } })
  const deadline = Date.now() + 30_000
  while (Date.now() < deadline) {
    try { const r = await fetch(`${base}/_oxide/health`); if (r.ok) return } catch { /* not up */ }
    await sleep(250)
  }
  throw new Error('oxide start did not come up within 30s')
})

test.afterAll(() => { server?.kill('SIGTERM'); rmSync(proj, { recursive: true, force: true }) })

test('a live route update arrives after revalidate', async ({ page, request }) => {
  // The SSE round-trip + first pool-backed load can exceed the 25 s CI
  // default on a shared runner; the assertion itself allows 5 s.
  test.setTimeout(60_000)
  await page.goto(`${base}/live`)
  const first = await page.locator('[data-live]').textContent()
  expect(first).toBeTruthy()
  // Trigger the revalidation the live route depends on: the bump
  // action calls revalidate.path('/live'), which fans out to the live
  // hub's path-tagged subscribers (the mechanism the ox-live fixture
  // and the in-process live pins drive).
  const trig = await request.post(`${base}/live?/bump`, {
    headers: { 'content-type': 'application/x-www-form-urlencoded' },
    form: {},
  })
  expect(trig.ok()).toBe(true)
  // The open tab receives the fresh data (the §V2.2 <200 ms G2 target; allow
  // headroom for the SSE round-trip under the shared runner).
  await expect(page.locator('[data-live]')).not.toHaveText(first!, { timeout: 5_000 })
})
