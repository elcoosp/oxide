import { test, expect } from '@playwright/test'
import { readFileSync, writeFileSync, mkdirSync, rmSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { spawn, type ChildProcess } from 'node:child_process'
import { setTimeout as sleep } from 'node:timers/promises'
import { existsSync } from 'node:fs'

// §V2-F14 acceptance: "Playwright offline mode: submit the form, go
// online, exactly one server-side insert."
//
// The fixture's `routes/outbox` page wires `enhance` with the real outbox
// (`@oxide-fw/core`); its `persist` action appends one line to
// `.oxide/outbox-inserts.log` in the app root. The spec drives the full
// loop: offline submit → outbox enqueue (`ox:form-queued`) → online flush
// (the SW fan-out or the `online` listener) → the retried POST replays
// the first execution's bytes with the action run exactly once.

const __dirname = dirname(fileURLToPath(import.meta.url))

const APP_ROOT = process.env.OXIDE_SMOKE_ROOT
  ? join(process.env.OXIDE_SMOKE_ROOT, 'examples', 'smoke-app-react')
  : join(__dirname, '..', '..', '..', 'examples', 'smoke-app-react')
const LOG = join(APP_ROOT, '.oxide', 'outbox-inserts.log')

// Every spec file spawns its own `oxide start` (the suite runs serially and
// shares the smoke fixture's .oxide dir); a dedicated port keeps this spec's
// outbox state from colliding with another spec's server.
const PORT = 3110
const BASE = `http://127.0.0.1:${PORT}`
const oxideBin = join(__dirname, '..', '..', '..', 'target', 'debug', process.platform === 'win32' ? 'oxide.exe' : 'oxide')
let server: ChildProcess | undefined

test.beforeAll(async () => {
  if (!existsSync(oxideBin)) {
    throw new Error(`oxide binary missing at ${oxideBin}; run \`cargo build -p oxide-fw-cli\` first`)
  }
  server = spawn(oxideBin, ['start', '--root', APP_ROOT, '--port', String(PORT)], {
    stdio: ['ignore', 'pipe', 'pipe'],
    env: { ...process.env },
  })
  const deadline = Date.now() + 30_000
  while (Date.now() < deadline) {
    try {
      const r = await fetch(`${BASE}/_oxide/health`)
      if (r.ok) return
    } catch { /* not up */ }
    await sleep(250)
  }
  throw new Error('oxide start did not come up within 30s')
})

test.afterAll(() => {
  server?.kill('SIGTERM')
})

function resetLog(): void {
  mkdirSync(join(APP_ROOT, '.oxide'), { recursive: true })
  rmSync(LOG, { force: true })
  writeFileSync(LOG, '')
}

function inserts(): string[] {
  try {
    return readFileSync(LOG, 'utf8').split('\n').filter(Boolean)
  } catch {
    return []
  }
}

test.describe('V2-F14 offline outbox acceptance', () => {
  test('offline submit flushes once online and a same-key replay never re-inserts', async ({
    page,
    context,
  }) => {
    resetLog()
    await page.goto(`${BASE}/outbox`)
    // Hydrate before going offline: a Firefox/WebKit page cut off mid-boot
    // falls into the router's 404 fallback instead of running the form.
    await page.waitForSelector('form[data-outbox-ready="true"]')

    // Offline: the submit enqueues instead of erroring — the form hears
    // `ox:form-queued` with the id that becomes the `x-oxide-idem` key.
    await context.setOffline(true)
    const queued = page.evaluate(
      () =>
        new Promise<string>((resolve) => {
          window.addEventListener('ox:form-queued', (e) => {
            resolve((e as CustomEvent<{ id: string }>).detail.id)
          })
        }),
    )
    await page.fill('input[name="text"]', 'one insert only')
    await page.click('button[type="submit"]')
    const id = await queued
    expect(id, 'the outbox queued the offline submit').toBeTruthy()
    expect(inserts(), 'nothing reached the server while offline').toEqual([])

    // Back online: the flush POSTs with the idempotency key; the server
    // runs the action once and answers its envelope.
    await context.setOffline(false)
    await page.waitForTimeout(500)
    // The outbox's `online` listener flushes; a slow runner may need the
    // SW fan-out (`OXIDE_OUTBOX_FLUSH`) instead — drive a flush through
    // the page either way.
    await page.evaluate(async () => {
      const mod = (await import('@oxide-fw/core')) as {
        outbox?: { flush: () => Promise<unknown> }
      }
      if (mod.outbox) await mod.outbox.flush()
    }).catch(() => undefined)
    await expect
      .poll(() => inserts().length, { timeout: 10_000 })
      .toBe(1)
    const first = inserts()[0]
    expect(first).toContain('one insert only')

    // The dedupe proof: replay the EXACT same POST (same key) at the HTTP
    // level — the server's idempotency stage answers the first
    // execution's bytes and the action does NOT run again.
    const replay = await page.evaluate(
      async ({ url, key }) => {
        const res = await fetch(url, {
          method: 'POST',
          headers: {
            'content-type': 'application/x-www-form-urlencoded;charset=UTF-8',
            'x-oxide-idem': key,
            accept: 'application/json',
          },
          body: 'text=one insert only',
        })
        return { status: res.status, body: await res.text() }
      },
      { url: `${BASE}/outbox?/persist`, key: id },
    )
    expect(replay.status, 'the replay answers the first execution').toBe(200)
    expect(inserts(), 'the replay never re-inserted').toEqual([first])
  })
})
