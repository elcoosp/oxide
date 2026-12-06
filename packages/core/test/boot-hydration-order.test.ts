// bootWithRouter island sequencing (§10.3) — the hydration-mismatch
// regression.
//
// Root cause: the island scan started on a microtask after
// `adapter.hydrate()` returned, but the real-React path defers the
// `hydrateRoot` call itself behind async chunk loads — on a warm module
// cache the island's `createRoot(host).render()` committed inside
// `<ox-island>` BEFORE hydration reached the host, and React 19 threw
// "Hydration failed because the server rendered HTML didn't match the
// client" on every fresh load. The fix: the scan starts only after the
// adapter's `whenHydrated` signal fires (post-commit, via the gate
// effect) — never on a timer.
//
// These tests pin the boot side of that contract with a fake adapter:
// the scan must not start while the signal is pending, must start once
// it resolves, must keep the legacy microtask behavior for adapters
// without the signal, and must never hang when the signal rejects.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { bootWithRouter, type BootAdapter } from '../src/client/boot.ts'
import type { ClientInput, Disposer } from '../src/types.ts'

interface Saved {
  window?: unknown
  document?: unknown
  location?: unknown
  history?: unknown
  fetch?: unknown
  __oxide?: unknown
  __oxideBoot?: unknown
}

function saveGlobals(): Saved {
  const g = globalThis as Record<string, unknown>
  return {
    window: g.window,
    document: g.document,
    location: g.location,
    history: g.history,
    fetch: g.fetch,
    __oxide: g.__oxide,
    __oxideBoot: g.__oxideBoot,
  }
}

function restoreGlobals(s: Saved): void {
  const g = globalThis as Record<string, unknown>
  for (const k of Object.keys(s)) {
    const v = (s as Record<string, unknown>)[k]
    if (v === undefined) delete g[k]
    else g[k] = v
  }
}

function islandHost() {
  const attrs: Record<string, string> = {
    'data-ox-island': 'Hero3D',
    'data-ox-chunk': 'Hero3D',
    'data-ox-strategy': 'load',
  }
  return {
    attrs,
    getAttribute(n: string): string | null {
      const v = attrs[n]
      return v === undefined ? null : v
    },
    hasAttribute(n: string) {
      return n in attrs
    },
    setAttribute(n: string, v: string) {
      attrs[n] = v
    },
  }
}

function makeDoc(hosts: Array<ReturnType<typeof islandHost>>): any {
  const listeners = new Map<string, Array<(e: unknown) => void>>()
  const root: any = {
    innerHTML: '<p>ssr</p>',
    addEventListener() {},
    removeEventListener() {},
    getAttribute() { return null },
    setAttribute() {},
    hasAttribute() { return false },
    querySelector() { return null },
    querySelectorAll() { return [] },
  }
  const doc: any = {
    addEventListener(t: string, f: (e: unknown) => void) {
      const l = listeners.get(t) ?? []
      l.push(f)
      listeners.set(t, l)
    },
    removeEventListener(t: string, f: (e: unknown) => void) {
      listeners.set(t, (listeners.get(t) ?? []).filter((x) => x !== f))
    },
    getElementById(id: string) {
      return id === 'root' ? root : null
    },
    querySelector() { return null },
    querySelectorAll(sel: string) {
      if (sel === 'ox-island[data-ox-chunk]') return hosts
      return []
    },
    dispatchEvent() { return true },
  }
  return doc
}

function installFakes(doc: any): void {
  const location = { href: 'http://x.test/', pathname: '/', search: '' }
  const history = {
    state: null as unknown,
    pushState(s: unknown) { this.state = s },
    replaceState(s: unknown) { this.state = s },
  }
  const g = globalThis as Record<string, unknown>
  g.window = { __oxide: { route: '/home', data: '' }, __oxideBoot: { loadChunk: async () => ({}) }, location }
  g.document = doc
  g.location = location
  g.history = history
  g.__oxide = { route: '/home', data: '' }
  g.__oxideBoot = { loadChunk: async () => ({}) }
}

const flush = async (ms = 10): Promise<void> => {
  await new Promise((r) => setTimeout(r, ms))
}

test('bootWithRouter: island scan waits for adapter.whenHydrated (§10.3)', async () => {
  const saved = saveGlobals()
  try {
    const host = islandHost()
    const doc = makeDoc([host])
    installFakes(doc)
    let resolveHydrated!: () => void
    const hydrated = new Promise<void>((r) => {
      resolveHydrated = r
    })
    const islandCalls: unknown[] = []
    let hydrateCalls = 0
    const adapter: BootAdapter = {
      hydrate(_r: Element, _i: ClientInput): Disposer {
        hydrateCalls++
        return () => {}
      },
      update(): void {},
      hydrateIsland(el: unknown): Disposer {
        islandCalls.push(el)
        return () => {}
      },
      whenHydrated: () => hydrated,
    }
    const dispose = bootWithRouter(adapter)
    // The root hydration ran synchronously; the island scan must NOT have
    // started while the signal is pending — no microtask ordering, no
    // IntersectionObserver timing, just the signal.
    await flush()
    assert.equal(hydrateCalls, 1, 'root hydration runs first')
    assert.equal(islandCalls.length, 0, 'no island hydration while whenHydrated is pending')
    resolveHydrated()
    await flush()
    assert.equal(islandCalls.length, 1, 'the scan starts once the signal resolves')
    assert.equal(islandCalls[0], host, 'the island host is hydrated')
    dispose()
  } finally {
    restoreGlobals(saved)
  }
})

test('bootWithRouter: adapters without whenHydrated keep the microtask scan (§10.3)', async () => {
  const saved = saveGlobals()
  try {
    const host = islandHost()
    const doc = makeDoc([host])
    installFakes(doc)
    const islandCalls: unknown[] = []
    const adapter: BootAdapter = {
      hydrate(): Disposer { return () => {} },
      update(): void {},
      hydrateIsland(el: unknown): Disposer {
        islandCalls.push(el)
        return () => {}
      },
    }
    const dispose = bootWithRouter(adapter)
    await flush()
    assert.equal(islandCalls.length, 1, 'legacy adapters still hydrate islands on the microtask')
    dispose()
  } finally {
    restoreGlobals(saved)
  }
})

test('bootWithRouter: a rejected whenHydrated still starts the island scan (§10.3)', async () => {
  const saved = saveGlobals()
  try {
    const host = islandHost()
    const doc = makeDoc([host])
    installFakes(doc)
    const islandCalls: unknown[] = []
    const adapter: BootAdapter = {
      hydrate(): Disposer { return () => {} },
      update(): void {},
      hydrateIsland(el: unknown): Disposer {
        islandCalls.push(el)
        return () => {}
      },
      whenHydrated: () => Promise.reject(new Error('signal boom')),
    }
    const dispose = bootWithRouter(adapter)
    await flush()
    assert.equal(islandCalls.length, 1, 'a failed signal must never hang the scan')
    dispose()
  } finally {
    restoreGlobals(saved)
  }
})
