// whenPageHydrated (§10.3) — the settlement signal the boot's island
// scan waits on.
//
// The promise must resolve on EVERY terminal path of the client root:
// the synchronous IR fallback paints immediately, and a real-render
// failure falls back to IR inside the chain (the gate never fires
// there). A tracker that never resolves would hang the island scan
// forever — islands would never hydrate. These tests pin the two
// paths a node test can drive (the gate-effect path needs a live DOM
// and is covered end to end in Chrome).
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { hydrate, whenPageHydrated, type OxElement } from '../src/hydrate.ts'
import { createFakeDom } from './helpers/fake-dom.ts'
import { setRouteComponentSource } from '../../core/src/client/route-manifest.ts'

const withTimeout = async (p: Promise<void>, ms = 2000): Promise<'resolved' | 'timeout'> => {
  let timer: ReturnType<typeof setTimeout> | undefined
  const timeout = new Promise<'timeout'>((r) => {
    timer = setTimeout(() => r('timeout'), ms)
  })
  const out = await Promise.race([p.then((): 'resolved' => 'resolved'), timeout])
  if (timer !== undefined) clearTimeout(timer)
  return out
}

test('whenPageHydrated: resolves immediately on the synchronous IR path (no manifest)', async () => {
  const dom = createFakeDom('<div id="root"><p>ssr</p></div>')
  const root = dom.root as unknown as OxElement
  if (!root) throw new Error('fixture root missing')
  hydrate(root, { route: 'routes/index', url: '/', params: {}, data: {} })
  assert.equal(await withTimeout(whenPageHydrated()), 'resolved', 'IR paint settles synchronously')
})

test('whenPageHydrated: resolves when the real render falls back to IR (§10.3 no-hang)', async () => {
  // A manifest route exists, so the real chain runs — but the fake DOM is
  // not a live Element, so the real mount throws and the chain falls back
  // to the IR paint. The settlement must still resolve (the gate never
  // fires on this path).
  setRouteComponentSource({
    manifest: { buildId: 't', routes: { 'routes/home/page': { entry_chunk: 'home.js' } } },
    loadChunk: async () => ({ default: () => null }),
  })
  try {
    const dom = createFakeDom('<div id="root"><p>ssr</p></div>')
    const root = dom.root as unknown as OxElement
    if (!root) throw new Error('fixture root missing')
    hydrate(root, { route: '/home', url: '/home', params: {}, data: {} })
    assert.equal(await withTimeout(whenPageHydrated()), 'resolved', 'fallback settles instead of hanging')
    assert.notEqual(root.innerHTML, '', 'the IR fallback painted')
  } finally {
    setRouteComponentSource(undefined)
  }
})
