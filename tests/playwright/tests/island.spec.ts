// Island fixture E2E against `oxide start`.
//
// Two things this covers that the fake-DOM tests can't:
//
//   1. Wire shape: the live server response carries the exact `<ox-island>`
//      markup the client boot script scans for, plus the injected
//      `<script type="module" src="/client/<boot>">` tag.
//   2. Real hydration: the browser loads the boot chunk, hydrates the
//      Counter with `react-dom/client`, and a click on the button advances
//      the value from its SSR-rendered 3 to 4.

import { test, expect } from '@playwright/test'
import { spawn, type ChildProcess } from 'node:child_process'
import { setTimeout as sleep } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'
import { existsSync } from 'node:fs'

const __dirname = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(__dirname, '..', '..', '..')
const smokeRoot = join(repoRoot, 'examples', 'smoke-app-react')
const oxideBin = join(repoRoot, 'target', 'debug', process.platform === 'win32' ? 'oxide.exe' : 'oxide')

let server: ChildProcess | undefined

test.beforeAll(async () => {
  if (!existsSync(oxideBin)) {
    throw new Error(
      `oxide binary missing at ${oxideBin}; run \`cargo build -p oxide-fw-cli\` first`,
    )
  }
  server = spawn(oxideBin, ['start', '--root', smokeRoot, '--port', '3101'], {
    stdio: ['ignore', 'pipe', 'pipe'],
    env: { ...process.env },
  })
  const deadline = Date.now() + 30_000
  let healthOk = false
  while (Date.now() < deadline) {
    try {
      const r = await fetch('http://127.0.0.1:3101/_oxide/health')
      if (r.ok) { healthOk = true; break }
    } catch { /* not up */ }
    await sleep(250)
  }
  if (!healthOk) {
    throw new Error('oxide start did not come up within 30s')
  }
  // `/_oxide/health` is a native prefix path — it returns before the SSR
  // renderer, worker pool, or adapter has touched anything. Warm the SSR
  // path with a `/` request that must produce the island markup; only then
  // is the server actually ready for the tests that follow. Without this,
  // the first test can race the renderer's cold start under CPU pressure
  // (observed on the `island.spec.ts:51` HTML assertion).
  const warmDeadline = Date.now() + 30_000
  while (Date.now() < warmDeadline) {
    try {
      const r = await fetch('http://127.0.0.1:3101/')
      if (r.ok) {
        const body = await r.text()
        if (body.includes('data-ox-island="Counter"')) return
      }
    } catch { /* not ready */ }
    await sleep(250)
  }
  throw new Error('oxide start served health but never warmed the SSR path within 30s')
})

test.afterAll(() => {
  server?.kill('SIGTERM')
})

test('server HTML carries the island markup and boot script', async ({ request }) => {
  // Bounded retry: the beforeAll warm-up covers the common cold-start race,
  // but under a full-suite run an occasional L0 miss on a shared-CPU box
  // can produce a partial first response. Retrying the request (not the
  // assertion) keeps the contract — if the server ever permanently stops
  // emitting the island markup, all three attempts fail and the assertion
  // below still fires with the final body.
  let lastHtml = ''
  let lastStatus = 0
  for (let attempt = 0; attempt < 3; attempt++) {
    const r = await request.get('http://127.0.0.1:3101/')
    lastStatus = r.status()
    lastHtml = await r.text()
    if (lastStatus === 200 && lastHtml.includes('data-ox-island="Counter"')) break
    await new Promise((res) => setTimeout(res, 200))
  }
  expect(lastStatus).toBe(200)
  const html = lastHtml
  expect(html).toContain('data-ox-island="Counter"')
  expect(html).toContain('data-ox-chunk="Counter"')
  expect(html).toContain('data-ox-strategy="load"')
  // Props are ODF-encoded (spec §9.5): base64("ODF1" + version + payload).
  // The magic prefix `T0RGMQ` is base64("ODF1"); asserting it pins the
  // wire format so a regression to raw JSON would fail loudly.
  expect(html).toMatch(/data-ox-props="T0RGMQ[A-Za-z0-9+/=]+"/)
  expect(html).toMatch(/<script type="module" src="\/client\/[^"]+"[^>]*nonce="[a-f0-9]+"[^>]*><\/script>/)
})

test('browser hydrates the counter island and a click advances it', async ({ page }) => {
  const errors: string[] = []
  page.on('console', (m) => { if (m.type() === 'error') errors.push(m.text()) })
  page.on('pageerror', (e) => errors.push(e.message))

  await page.goto('http://127.0.0.1:3101/')

  // The island host exists and carries the attributes the boot scanner reads.
  const island = page.locator('ox-island[data-ox-chunk="Counter"]')
  await expect(island).toHaveCount(1)

  // SSR value: the button text is 3 (from `props.initial`).
  const value = island.locator('button span')
  await expect(value).toHaveText('3')

  // React hydration is complete once the boot chunk's effect has run. Wait
  // for the boot marker the module sets before React's own event listeners
  // bind (hydration is async; a click before it lands is a silent no-op).
  // Wait for `done`, not `pending` — the client sets `pending` synchronously
  // on entry (double-hydration guard) and `done` only after the framework
  // adapter has attached its event listeners. Clicking between those two
  // points is a silent no-op.
  await page.waitForFunction(
    () => {
      const el = document.querySelector('ox-island[data-ox-chunk="Counter"]')
      return !!el && el.getAttribute('data-ox-hydrated') === 'done'
    },
    { timeout: 10_000 },
  )

  // Click: the SSR'd markup and React's own DOM must be in sync, so the
  // increment updates the SAME span React found in the tree.
  await island.locator('button').click()
  await expect(value).toHaveText('4', { timeout: 5_000 })

  // Click again to confirm it's a live counter, not a one-shot.
  await island.locator('button').click()
  await expect(value).toHaveText('5')

  // No page-level errors during hydration.
  expect(errors).toEqual([])
})

test('home page h1 renders alongside the island', async ({ page }) => {
  await page.goto('http://127.0.0.1:3101/')
  // Scoped by role+name: the HMR fixture (`<HmrTarget/>`) renders a SECOND
  // h1 on this page — a bare `locator('h1')` is a strict-mode violation.
  await expect(page.getByRole('heading', { name: 'Home', exact: true })).toHaveText('Home')
})
