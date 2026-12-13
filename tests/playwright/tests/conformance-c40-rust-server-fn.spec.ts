// §V2-R01 C40 — Rust server function callable from the client (F08, binary only).
//
// A `*.server.rs` export is callable from the client over `/_oxide/fn/<id>`
// (the Rust function host, Binary/Docker only — the matrix refuses `rustFns`
// elsewhere). Builds a temp fixture with a `*.server.rs` function, builds
// with `rustFns: true`, starts `oxide start` (the binary server), and asserts
// the client can call the Rust fn over the ops plane. CI `playwright` job.
import { test, expect } from '@playwright/test'
import { spawn, execSync, type ChildProcess } from 'node:child_process'
import { setTimeout as sleep } from 'node:timers/promises'
import {mkdtempSync, writeFileSync, rmSync, existsSync, mkdirSync, symlinkSync} from 'node:fs'
import { join, dirname } from 'node:path'
import { fileURLToPath } from 'node:url'

const __dirname = dirname(fileURLToPath(import.meta.url))
const repoRoot = join(__dirname, '..', '..', '..')
const oxideBin = join(repoRoot, 'target', 'debug', process.platform === 'win32' ? 'oxide.exe' : 'oxide')
const base = 'http://127.0.0.1:3220'
const proj = mkdtempSync(join(repoRoot, 'examples', 'smoke-app-react', '.e2e-oxide-c40--'))
function writeFixture(rel: string, content: string) {
  mkdirSync(join(proj, dirname(rel)), { recursive: true })
  writeFileSync(join(proj, rel), content)
}

let server: ChildProcess | undefined
const serverLog: string[] = []

test.beforeAll(async () => {
  test.setTimeout(120_000)
  if (!existsSync(oxideBin)) throw new Error(`oxide binary missing at ${oxideBin}; run \`cargo build -p oxide-fw-cli\` first`)
  // No `rustFns` config key exists: native server functions are
  // discovered from *.server.rs sources + a cdylib Cargo project
  // (phase_native), which the Cargo.toml fixture below provides.
  writeFixture('oxide.config.ts', `import react from '@oxide-fw/react'
import { defineConfig } from '@oxide-fw/core'
export default defineConfig({
  framework: react({ ssr: 'real' }),
  routes: { dir: 'src/routes' },
  adapter: 'binary',
})
`)
  writeFixture('Cargo.toml',
    `[package]\nname = "c40-fixture"\nversion = "0.1.0"\nedition = "2021"\n\n[lib]\ncrate-type = ["cdylib", "rlib"]\npath = "src/routes/index/rust.server.rs"\n\n[dependencies]\noxide-rustfn = { path = "${join(repoRoot, 'crates', 'rustfn').replace(/\\/g, '/')}" }\n\n# Its own workspace root: the fixture may live under the oxide repo\n# (never a member of that workspace).\n[workspace]\n`,
  )
  // The page imports the Rust fn through its generated client stub
  // (`__oxide_call_fn(<id>, args)` POSTing to `/_oxide/fn/<id>` with the
  // bare-args JSON body) — the §9.4 id is a per-build hash of file +
  // export + build secret, never the plain fn name.
  writeFixture('src/routes/index/page.tsx', `import { useState } from 'react'
import { rust_hello } from './rust.server.rs'

export default function Page() {
  const [msg, setMsg] = useState('')
  return (
    <main>
      <button data-rust-call="" onClick={async () => setMsg(await rust_hello('Ada'))}>
        {msg || 'call'}
      </button>
    </main>
  )
}
`)
  // A Rust server function: the host loads it as a cdylib and exports it over
  // `/_oxide/fn/<id>`. The ABI is bytes-in / bytes-out (§V2-F08).
  // The real macro contract (crates/macros): no attributes, one typed
  // input, a `Result<T, ServerError>` return; the fn ident is the
  // registration name the `/_oxide/fn/<id>` route serves.
  writeFixture('src/routes/index/rust.server.rs',
    `use oxide_rustfn::ServerError;\n\n` +
      `#[oxide_rustfn::server_fn]\n` +
      `pub fn rust_hello(who: String) -> Result<String, ServerError> { Ok(format!("hello from rust, {}", who)) }\n\n` +
      // The host loads the cdylib through its `oxide_fn_table` export —
      // without the table macro the library refuses to register (RFN-003).
      `oxide_rustfn::export_table!(rust_hello);\n`,
  )
    // Resolve react/@oxide-fw/* like the workspace fixtures do: link the
  // smoke app's installed node_modules (the temp root has no ancestors
  // with the packages, so SSR imports would fall back to the shell).
  try {
    execSync(`"${oxideBin}" build --root "${proj}"`, { stdio: 'pipe' })
  } catch (e) {
    // Surface the CLI's own diagnostic (cargo error, RFN code) instead of
    // a bare "Command failed" so a platform-specific build failure is
    // readable from the CI log.
    const out = e as { stdout?: Buffer; stderr?: Buffer }
    throw new Error(
      `fixture build failed:\n${String(out.stdout ?? '')}\n${String(out.stderr ?? '')}`,
    )
  }
  server = spawn(oxideBin, ['start', '--root', proj, '--port', '3220'], { stdio: ['ignore', 'pipe', 'pipe'], env: { ...process.env } })
  // Keep the serve log so a failed call on one platform names its cause
  // (the native mount warning, a pool timeout) in the assertion.
  server.stdout?.on('data', (c: Buffer) => serverLog.push(c.toString('utf8')))
  server.stderr?.on('data', (c: Buffer) => serverLog.push(c.toString('utf8')))
  const deadline = Date.now() + 30_000
  while (Date.now() < deadline) {
    try { const r = await fetch(`${base}/_oxide/health`); if (r.ok) return } catch { /* not up */ }
    await sleep(250)
  }
  throw new Error('oxide start did not come up within 30s')
})

test.afterAll(async () => {
  const s = server
  server = undefined
  if (s && s.exitCode === null && s.signalCode === null) {
    await new Promise<void>((resolve) => {
      s.once('exit', () => resolve())
      s.kill('SIGTERM')
      setTimeout(() => { try { s.kill('SIGKILL') } catch { /* gone */ } }, 5000)
    })
  }
  // Windows keeps handles open briefly after exit (dylib, worker pipes) —
  // a forced recursive remove can still EPERM. Retry, then give up: a
  // leftover fixture dir is harmless, a failed afterAll is not.
  for (let i = 0; i < 10; i++) {
    try { rmSync(proj, { recursive: true, force: true }); return } catch { await sleep(300) }
  }
})

test('a Rust server function is callable from the client', async ({ page }) => {
  const browserErrors: string[] = []
  page.on('console', (m) => { if (m.type() === 'error') browserErrors.push(m.text()) })
  page.on('pageerror', (e) => browserErrors.push(e.message))
  await page.goto(base)
  await page.locator('[data-rust-call]').click()
  try {
    await expect(page.locator('[data-rust-call]')).toHaveText('hello from rust, Ada', { timeout: 10_000 })
  } catch (e) {
    throw new Error(
      `${(e as Error).message}\nbrowser errors: ${browserErrors.join(' | ')}\n` +
        `serve log tail:\n${serverLog.join('').slice(-2500)}`,
    )
  }
})
