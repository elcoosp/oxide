// Oxide conformance suite (spec §22, D20 + §V2-R01): ONE assertion set run
// against ALL FOUR framework adapters. A release is blocked if any adapter
// regresses — `test/conformance.test.ts` asserts every v0.1 assertion passes
// for EVERY adapter, and `run.ts` prints the table and exits non-zero on any
// failure.
//
// §V2-R01 migration: the v0.1 checks live in the `V01_CHECKS` array below as
// `(c: CheckCtx) => detail` functions (their bodies are the pre-R01 checks
// verbatim, with `adapter`/`opts`/`name`/`marker`/`render` rebinding onto the
// `CheckCtx` argument). `runSuite` runs them for backward compatibility (the
// `conformance.test.ts` guard); the registry (`conformance/assertions/v01.ts`)
// wraps each entry into a `§V2-R01` assertion descriptor so the new runner
// dispatches them through the same skip engine as the C25–C47 set — without
// changing a single check.
//
// The suite uses the CORE client runtime (packages/oxide): createRouter,
// enhance, hydrateIslands — the same modules apps ship — plus a hand-rolled
// fake DOM (no jsdom, no deps).

import nodeAssert from 'node:assert/strict'
import type { FrameworkAdapter, ClientInput } from '../packages/core/src/types.ts'
import { createRouter } from '../packages/core/src/client/router.ts'
import { decodeIslandProps, hydrateIslands, hydrateMixedIslands, type IslandsAdapter } from '../packages/core/src/client/islands.ts'
import { enhance } from '../packages/core/src/client/enhance.ts'
import { serverFn, getServerFn, revalidate, _revalidateLog } from '../packages/core/src/server/index.ts'
import { encodeLite } from '../packages/core/test/helpers/odf-lite.ts'
import { createFakeDom, simulateSwap } from '../packages/react/test/helpers/fake-dom.ts'
import { parseSearch, type StandardSchemaV1Like } from '../packages/core/src/client/search-params.ts'
import { tt } from '../packages/core/src/client/tt.ts'
import { search, type StaticDoc, type StaticIndex } from '../packages/core/src/client/searchEngine.ts'
import { atlasRoutes as atlas, expect, asRenderInput, type AtlasRoute } from './atlas/atlas.ts'

export interface Assertion {
  name: string
  pass: boolean
  detail?: string
}

export interface SuiteOptions {
  /** Build-generated island chunk map (§10.3) — each island is its own chunk. */
  islandChunks?: Record<string, unknown>
}

export type Adapter = FrameworkAdapter

// ---------------------------------------------------------------------------
// Framework markers (the per-adapter slice of the single assertion set)
// ---------------------------------------------------------------------------

const MARKERS: Record<string, { root: RegExp; extra?: RegExp }> = {
  react: { root: /data-reactroot/ },
  vue: { root: /data-v-app/, extra: /data-v-[0-9a-f]{6}/ },
  svelte: { root: /class="[^"]*svelte-[0-9a-f]{6}"/ },
  solid: { root: /data-solid/, extra: /data-hk="[0-9a-f]{6}-\d+"/ },
}

// ---------------------------------------------------------------------------
// The per-adapter context a v0.1 check closes over (the §V2-R01 migration
// rebinds the old `adapter`/`opts`/`name`/`marker`/`render` locals onto this).
// ---------------------------------------------------------------------------

export interface CheckCtx {
  adapter: Adapter
  opts: SuiteOptions
  name: string
  marker: { root: RegExp; extra?: RegExp }
  render: (r: AtlasRoute) => Promise<string>
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const decoder = new TextDecoder()

/** Narrowing helper for noUncheckedIndexedAccess; throws instead of
 *  returning T | undefined. Same pattern as core tests. */
function mustEl<T>(arr: readonly T[], i: number): T {
  const v = arr[i]
  if (v === undefined) throw new Error(`conformance: index ${i} out of bounds`)
  return v
}

/** Bridge the fake-DOM element to Element at the test-fixture boundary.
 *  FakeElement implements a small subset of the DOM; a real Element has
 *  100+ members no hand-built fake can honestly satisfy. This is the one
 *  documented assertion per fake-DOM interaction (same rationale as asDoc
 *  in scripts.test.ts). */
function asElement(v: { innerHTML: string; ownerDocument?: unknown }): Element {
  return v as unknown as Element
}


async function drain(stream: ReadableStream<Uint8Array>): Promise<{ chunks: string[]; html: string }> {
  const chunks: string[] = []
  for await (const chunk of stream) chunks.push(decoder.decode(chunk))
  return { chunks, html: chunks.join('') }
}

const tick = (ms = 5): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms))

function assert(condition: unknown, message: string): void {
  if (!condition) throw new Error(message)
}

/** deepEqual with a thrown Error so the assertion detail lands in `detail`. */
function deepEqual<T>(actual: T, expected: T, message: string): void {
  try {
    nodeAssert.deepEqual(actual, expected, message)
  } catch (err) {
    throw new Error(`${message} (${err instanceof Error ? err.message : String(err)})`)
  }
}

// ---------------------------------------------------------------------------
// The v0.1 checks — one entry per assertion. `fn` returns the detail string
// on success and throws on failure (the runner turns a throw into a FAIL).
// The bodies are the pre-§V2-R01 checks verbatim, with the five captured
// locals rebound onto `c: CheckCtx`.
// ---------------------------------------------------------------------------

export interface CheckEntry {
  id: string
  name: string
  fn: (c: CheckCtx) => Promise<string> | string
}

export const V01_CHECKS: readonly CheckEntry[] = [
  {
    id: 'contract-manifest',
    name: 'contract: manifest shape (§7)',
    fn: (c) => {
      const { adapter, name } = c
      assert(adapter.contract === 1, 'contract must be 1')
      assert(typeof adapter.name === 'string' && adapter.name.length > 0, 'name required')
      assert(Array.isArray(adapter.extensions) && adapter.extensions.length > 0, 'extensions required')
      assert(adapter.capabilities.islands === true, 'islands capability required (§10.3)')
      assert(['native', 'core'].includes(adapter.capabilities.suspense), "suspense must be 'native' | 'core'")
      assert(['refresh', 'component', 'full'].includes(adapter.capabilities.hmr), 'hmr must be refresh|component|full')
      const plugins = adapter.plugins({})
      assert(Array.isArray(plugins) && plugins.every((p) => typeof p.name === 'string'), 'plugins() returns named plugins')
      const expected = { react: 'native', vue: 'core', svelte: 'core', solid: 'native' }[name]
      assert(expected === undefined || adapter.capabilities.suspense === expected, `suspense must be '${expected}' for ${name}`)
      return `suspense=${adapter.capabilities.suspense} hmr=${adapter.capabilities.hmr}`
    },
  },
  {
    id: 'ssr-home',
    name: 'ssr: home route content + framework marker',
    fn: async (c) => {
      const { render, marker, name } = c
      const html = await render({ ...atlas.home })
      assert(html.startsWith(expect.layout.doctype), 'doctype first')
      assert(html.includes(expect.home.content), 'route content rendered')
      assert(html.includes(expect.home.intro), 'loader data interpolated')
      assert(html.includes(expect.home.title), 'title rendered')
      assert(marker.root.test(html), `framework root marker for ${name}`)
      if (marker.extra) assert(marker.extra.test(html), `framework flavor marker for ${name}`)
      return `marker=${marker.root}`
    },
  },
  {
    id: 'ssr-document-structure',
    name: 'ssr: document structure + merged head',
    fn: async (c) => {
      const { render } = c
      const html = await render({ ...atlas.home })
      assert(html.includes(expect.layout.charset), 'charset meta')
      assert(html.includes(expect.layout.viewport), 'layout viewport meta')
      assert(html.includes('content="Atlas home route"'), 'loader head meta merged')
      assert(html.includes('content="atlas-home"'), 'page <head> wrapper extracted (§7 head extraction)')
      const headEnd = html.indexOf('</head>')
      assert(headEnd > 0 && html.slice(0, headEnd).includes('content="atlas-home"'), 'extracted meta lives in <head>')
      return 'layout ⊕ loader ⊕ page head'
    },
  },
  {
    id: 'hydration-deterministic-home',
    name: 'hydration: deterministic markup, home (no mismatch)',
    fn: async (c) => {
      const { render } = c
      const a = await render({ ...atlas.home })
      const b = await render({ ...atlas.home })
      assert(a === b, 'render twice → byte-identical (deterministic hydration markup, §7.2)')
      return `${a.length} bytes`
    },
  },
  {
    id: 'hydration-deterministic-blog',
    name: 'hydration: deterministic markup, blog/[slug]',
    fn: async (c) => {
      const { render } = c
      const a = await render({ ...atlas.blog })
      const b = await render({ ...atlas.blog })
      assert(a === b, 'render twice → byte-identical')
      return `${a.length} bytes`
    },
  },
  {
    id: 'ssr-params-data',
    name: 'ssr: params + data reach the page (blog/[slug])',
    fn: async (c) => {
      const { render } = c
      const html = await render({ ...atlas.blog })
      assert(html.includes(expect.blog.title), 'route title + template applied')
      assert(html.includes(expect.blog.post), 'data title')
      assert(html.includes(expect.blog.byline), 'param + author byline')
      assert(html.includes(expect.blog.body), 'body data')
      for (const item of expect.blog.comments) assert(html.includes(item), `comment: ${item}`)
      return 'params+data ok'
    },
  },
  {
    id: 'streaming-shell',
    name: 'streaming: shell carries boundary placeholder + fallback',
    fn: async (c) => {
      const { adapter } = c
      const { chunks, html } = await drain(adapter.render(asRenderInput(atlas.streaming)))
      const shell = chunks.slice(0, 2).join('')
      assert(shell.includes("<template data-ox-b='0'>"), 'template[data-ox-b] placeholder in shell (§7.1)')
      assert(shell.includes(expect.streaming.fallback), 'fallback content in placeholder')
      assert(!shell.includes(expect.streaming.resolved), 'resolution NOT in the shell')
      assert(html.includes(expect.streaming.resolved), 'resolution arrives later in the stream')
      return `${chunks.length} chunks`
    },
  },
  {
    id: 'streaming-resolution',
    name: 'streaming: deferred resolution chunk + swapper script',
    fn: async (c) => {
      const { adapter } = c
      const { chunks } = await drain(adapter.render(asRenderInput(atlas.streaming)))
      const later = chunks.slice(2).join('')
      assert(later.includes("<template data-ox-c='0'>"), 'template[data-ox-c] resolution (§7.1)')
      assert(later.includes(expect.streaming.resolved), 'resolved content')
      assert(later.includes("('0')"), 'swapper IIFE with boundary id baked in')
      assert(later.includes('ox:swap'), 'swapper dispatches the ox:swap CustomEvent')
      assert(later.includes('replaceWith'), 'DOM-API-only swapper (CSP-safe, no eval)')
      return 'resolution + swapper'
    },
  },
  {
    id: 'streaming-swap',
    name: 'streaming: swap lands resolved content in the DOM',
    fn: async (c) => {
      const { adapter } = c
      const { chunks } = await drain(adapter.render(asRenderInput(atlas.streaming)))
      const dom = createFakeDom(chunks.slice(0, 2).join(''))
      let swaps = 0
      dom.doc.addEventListener('ox:swap', () => swaps++)
      assert(simulateSwap(dom.doc, chunks.slice(2).join('')), 'swapper found placeholder + resolution')
      assert(swaps === 1, 'ox:swap dispatched once')
      assert(dom.body!.innerHTML.includes(expect.streaming.resolved), 'resolved content replaced the placeholder')
      assert(!dom.doc.querySelector("template[data-ox-b='0']"), 'placeholder removed')
      return 'swap ok'
    },
  },
  {
    id: 'streaming-non-template-host',
    name: 'streaming: a non-template boundary host swaps too',
    fn: () => {
      const host = `<ox-defer data-ox-b='0'><p>fallback</p></ox-defer>`
      const dom = createFakeDom(`<body>${host}</body>`)
      let swaps = 0
      dom.doc.addEventListener('ox:swap', () => swaps++)
      const resolution = `<template data-ox-c='0'><p>resolved</p></template>`
      assert(simulateSwap(dom.doc, resolution), 'swapper found the framework host')
      assert(swaps === 1, 'ox:swap dispatched once')
      assert(dom.body!.innerHTML.includes('resolved'), 'resolved content replaced the host')
      assert(!dom.doc.querySelector("[data-ox-b='0']"), 'host removed')
      return 'attribute-only selector'
    },
  },
  {
    id: 'streaming-rejected',
    name: 'streaming: rejected boundary streams the error boundary',
    fn: async (c) => {
      const { adapter } = c
      const { chunks, html } = await drain(adapter.render(asRenderInput(atlas.streamingError)))
      assert(html.includes(expect.error.boundary), 'error boundary in the stream (§10.2 step 5)')
      assert(html.includes(expect.streamingError.message), 'error message surfaced')
      const later = chunks.slice(2).join('')
      assert(later.includes('data-ox-c'), 'error streamed as a boundary resolution')
      return 'error mapped to core model'
    },
  },
  {
    id: 'error-boundary',
    name: 'error: thrown render renders the error boundary',
    fn: async (c) => {
      const { render } = c
      const html = await render({ ...atlas.error })
      assert(html.includes(expect.error.boundary), 'render-crate error boundary shape')
      assert(html.includes(expect.error.message), 'error message rendered')
      assert(!html.includes(expect.home.content), 'page content replaced by the boundary')
      return 'OX-500'
    },
  },
  {
    id: 'not-found',
    name: 'not-found: boundary renders for missing routes',
    fn: async (c) => {
      const { render } = c
      const html = await render({ ...atlas.notFound })
      assert(html.includes(expect.notFound.marker), 'not-found marker')
      assert(html.includes(expect.notFound.status), '404 status text')
      return 'not-found ok'
    },
  },
  {
    id: 'head-title-template',
    name: 'head: title template %s applied',
    fn: async (c) => {
      const { render } = c
      const html = await render({ ...atlas.head })
      assert(html.includes(expect.head.title), 'layout %s template + route title merged')
      return expect.head.title
    },
  },
  {
    id: 'head-merged',
    name: 'head: loader + page + layout head merged',
    fn: async (c) => {
      const { render } = c
      const html = await render({ ...atlas.head })
      assert(html.includes(expect.head.description), 'loader/defineMeta description meta')
      assert(html.includes(expect.head.pageExtracted), 'page-extracted head element')
      assert(html.includes(expect.head.layout), 'layout meta still present')
      return '3 sources merged'
    },
  },
  {
    id: 'head-neutral-model',
    name: 'head: head(ctx) returns the neutral HeadTags model',
    fn: (c) => {
      const { adapter } = c
      const ctx = {
        route: atlas.head.route, url: atlas.head.url, params: atlas.head.params,
        data: { title: 'Head Test', description: 'Head route description' },
        locals: { 'oxide:head': { titleTemplate: '%s · Atlas', meta: [{ name: 'x-atlas', content: 'ctx-locals' }], link: [], style: [], script: [] } },
      }
      const tags = adapter.head(ctx)
      assert(tags.title === 'Head Test', 'title from data')
      assert(tags.titleTemplate === '%s · Atlas', 'titleTemplate in the model (route-supplied via ctx.locals; adapters invent none)')
      assert(tags.meta.some((m) => m.content === 'ctx-locals'), 'route head tags via ctx.locals merged')
      assert(Array.isArray(tags.link) && Array.isArray(tags.style) && Array.isArray(tags.script), 'neutral model arrays')
      return 'neutral model ok'
    },
  },
  {
    id: 'islands-markup',
    name: 'islands: ox-island markup with props + chunk (§10.3)',
    fn: async (c) => {
      const { render } = c
      const html = await render({ ...atlas.islands })
      assert(html.includes(expect.islands.open), 'island host + component')
      assert(html.includes(expect.islands.chunk), 'chunk reference')
      assert(html.includes(expect.islands.strategy), 'strategy directive')
      const m = /data-ox-props='([^']+)'/.exec(html)
      assert(m, 'props attribute present')
      // PERF-01: props ride ODF (JSON fallback for the non-subset);
      // decodeIslandProps sniffs and handles both.
      if (m === null) throw new Error("conformance: island props missing")
      const propsB64 = m[1]
      if (propsB64 === undefined) throw new Error("conformance: island props empty")
      const props = decodeIslandProps(propsB64)
      deepEqual(props, expect.islands.props, 'props round-trip')
      assert(html.includes(expect.islands.ssr), 'SSR content inside the island')
      return 'markup + props ok'
    },
  },
  {
    id: 'islands-hydrate',
    name: 'islands: core loader hydrates the host + handlers work',
    fn: async (c) => {
      const { adapter, opts, render } = c
      const html = await render({ ...atlas.islands })
      const dom = createFakeDom(html)
      const host = dom.doc.querySelector('ox-island')
      assert(host, 'island host in SSR markup')
      const before = host!.innerHTML
      let dispatched = 0
      const dispose = hydrateIslands({
        adapter: {
          hydrateIsland: (el, mod, props) => {
            dispatched++
            return adapter.hydrateIsland!(el as Element, mod, props)
          },
        },
        doc: dom.doc,
        loadChunk: async (chunk) => {
          const mod = opts.islandChunks?.[chunk]
          assert(mod, `island chunk '${chunk}' resolvable`)
          return mod
        },
      })
      await tick()
      assert(dispatched === 1, 'loader dispatched into adapter.hydrateIsland (§10.3)')
      assert(host!.innerHTML === before, 'island hydration renders identical markup')
      const button = host!.querySelector('button')
      assert(button, 'interactive island content')
      button!.dispatchEvent({ type: 'click' })
      assert(host!.innerHTML.includes('>4</span>'), 'handler updated the island via client update')
      dispose()
      return 'load strategy + hydration ok'
    },
  },
  {
    id: 'actions-js-off',
    name: 'actions: JS-off POST re-render applies form data',
    fn: async (c) => {
      const { render } = c
      const after = await render({ ...atlas.actions })
      assert(after.includes(expect.actions.form), 'plain POST form (works with JS off)')
      assert(after.includes(expect.actions.applied), 'form data applied by the action re-render')
      assert(after.includes(expect.actions.result), 'action result rendered')
      const before = await render({ ...atlas.actionsEmpty })
      assert(before.includes(expect.actions.pending), 'no data → pending marker')
      return 'progressive enhancement ok'
    },
  },
  {
    id: 'actions-enhance',
    name: 'actions: enhance POSTs and applies the result (JS on)',
    fn: async () => {
      const posts: Array<{ url: string; method: string }> = []
      const applied: unknown[] = []
      const listeners = new Map<string, Array<(e: unknown) => void>>()
      const form = {
        getAttribute(n: string) { return n === 'action' ? 'http://atlas.test/actions' : null },
        hasAttribute(n: string) { return n === 'action' },
        addEventListener(type: string, fn: (e: unknown) => void) { listeners.set(type, [...(listeners.get(type) ?? []), fn]) },
        removeEventListener(type: string, fn: (e: unknown) => void) { listeners.set(type, (listeners.get(type) ?? []).filter((f) => f !== fn)) },
        dispatchEvent(ev: { type: string }) {
          for (const fn of listeners.get(ev.type) ?? []) fn({ ...ev, preventDefault: () => {} })
          return true
        },
      }
      const dispose = enhance(form, {
        fetch: (async (input: string | Request | URL, init?: RequestInit) => {
          const req = new Request(input, init)
          posts.push({ url: req.url, method: req.method })
          return new Response(JSON.stringify({ ok: true, message: 'Hello Grace' }), { headers: { 'content-type': 'application/json' } })
        }) as typeof fetch,
        getFormData: () => { const fd = new FormData(); fd.append('name', 'Grace'); return fd },
        applyResult: (result) => applied.push(result),
      })
      form.dispatchEvent({ type: 'submit' })
      await tick(10)
      dispose()
      assert(posts.length === 1, 'one POST per submit')
      assert(mustEl(posts, 0).method === 'POST', 'actions are POST-only (§17.1)')
      assert(mustEl(posts, 0).url.endsWith('/actions'), 'form action target')
      deepEqual(applied[0], { ok: true, message: 'Hello Grace' }, 'action result applied')
      return 'enhance ok'
    },
  },
  {
    id: 'server-fns',
    name: 'server-fns: registry dispatch via stub POST shape',
    fn: async () => {
      const hello = serverFn('atlas-hello', (who: string) => ({ ok: true, data: `Hello ${who}` }))
      assert(hello.$$oxideServerFn === true, 'server fn tagged (§9.4)')
      assert(getServerFn('atlas-hello') === hello, 'registered under its id')
      const req = new Request('http://atlas.test/_oxide/fn/atlas-hello', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ args: ['Grace'] }),
      })
      assert(req.method === 'POST', 'POST shape')
      const body = (await req.json()) as { args: string[] }
      const result = await (getServerFn('atlas-hello') as (...a: unknown[]) => unknown)(...body.args)
      deepEqual(result, { ok: true, data: 'Hello Grace' }, 'dispatch result')
      return 'POST /_oxide/fn/<id> ok'
    },
  },
  {
    id: 'cache-revalidate',
    name: 'cache: revalidate event shapes + cache meta',
    fn: async (c) => {
      const { render } = c
      const before = _revalidateLog.length
      const tagEv = revalidate.tag('atlas:posts')
      const pathEv = revalidate.path('/blog')
      const fresh = _revalidateLog.slice(before)
      deepEqual(tagEv, { type: 'tag', tag: 'atlas:posts' }, 'tag event shape (§11.3)')
      deepEqual(pathEv, { type: 'path', path: '/blog' }, 'path event shape')
      deepEqual(fresh, [tagEv, pathEv], 'recorded in order')
      const html = await render({ ...atlas.cached })
      assert(html.includes(expect.cached.meta), 'cache policy surfaced (tags + life)')
      return 'shapes ok'
    },
  },
  {
    id: 'router-goto',
    name: 'router: goto dispatches adapter.update via createRouter (§8.4)',
    fn: async (c) => {
      const { adapter, name: _name } = c
      void _name
      const listeners = new Map<string, Array<(e: unknown) => void>>()
      const doc = {
        addEventListener(type: string, fn: (e: unknown) => void) { listeners.set(type, [...(listeners.get(type) ?? []), fn]) },
        removeEventListener(type: string, fn: (e: unknown) => void) { listeners.set(type, (listeners.get(type) ?? []).filter((f) => f !== fn)) },
        querySelectorAll() { return [] },
      }
      const history = { state: null as unknown, pushState(s: unknown) { history.state = s }, replaceState(s: unknown) { history.state = s } }
      const location = { href: 'http://atlas.test/', pathname: '/', search: '' }
      const fetchStub = (async () =>
        new Response(encodeLite({
          route: 'routes/blog/[slug]', url: '/blog/nav', params: { slug: 'nav' },
          data: { title: 'POST title', author: 'Ada Lovelace', body: 'One core, four frameworks.' },
        }), { headers: { 'content-type': 'application/oxide+odf' } })) as typeof fetch
      const dom = createFakeDom('<div id="root"></div>')
      const root = dom.root!
      const disposeMount = adapter.mount(asElement(root), { route: 'routes/index', url: '/', params: {}, data: { framework: 'every framework' } })
      assert(root.innerHTML.includes(expect.home.content), 'SPA mount rendered the shell')
      const updates: Array<ClientInput> = []
      const router = createRouter({
        adapter: {
          update(input) {
            updates.push(input)
            adapter.update(input)
          },
        },
        manifest: { routes: {} },
        doc: doc,
        history: history,
        location: location,
        fetch: fetchStub,
      })
      const disposeRouter = router.attach()
      await router.goto('/blog/nav')
      assert(updates.length === 1, 'goto dispatched adapter.update exactly once')
      {
        const u0 = mustEl(updates, 0)
        const u0data = u0.data
        const u0title = u0data !== null && typeof u0data === 'object' && 'title' in u0data
          ? (u0data as { title: unknown }).title
          : undefined
        assert(u0title === 'POST title', 'ODF route data decoded (§9.5)')
      }
      assert(root.innerHTML.includes('POST title'), 'adapter.update swapped the route tree in the DOM')
      assert(root.innerHTML.includes('By Ada Lovelace · nav'), 'params decoded')
      disposeRouter()
      disposeMount()
      return 'goto → update → DOM swap'
    },
  },
  {
    id: 'streaming-out-of-order',
    name: 'streaming: deferred boundaries resolve out of declaration order (§7.1)',
    fn: async (c) => {
      const { adapter } = c
      const comments = new Promise((resolve) =>
        setTimeout(
          () =>
            resolve([
              { author: 'Grace Hopper', body: 'First comment' },
              { author: 'Alan Turing', body: 'Second comment' },
            ]),
          30,
        ),
      )
      const meta = new Promise((resolve) =>
        setTimeout(() => resolve(expect.streaming.metaResolved), 0),
      )
      const input = asRenderInput({
        route: 'routes/streaming',
        url: '/streaming',
        params: {},
        data: { comments, meta },
        head: { title: 'Streaming', meta: [], link: [], style: [], script: [] },
      })
      const { html } = await drain(adapter.render(input))
      const commentsAt = html.indexOf('First comment')
      const metaAt = html.indexOf(expect.streaming.metaResolved)
      assert(commentsAt > 0, `the comments boundary resolved: ${html.slice(-600)}`)
      assert(metaAt > 0, `the meta boundary resolved: ${html.slice(-600)}`)
      assert(
        metaAt < commentsAt,
        `meta (settles first) streams before comments (settles second): meta@${metaAt} comments@${commentsAt}`,
      )
      return 'resolution order follows settlement order'
    },
  },
  {
    id: 'router-prefetch',
    name: 'router: prefetch fetches /__data and a later goto reuses it (§8.4)',
    fn: async (c) => {
      const { adapter: _adapter } = c
      void _adapter
      let fetches = 0
      const listeners = new Map<string, Array<(e: unknown) => void>>()
      const doc = {
        addEventListener(type: string, fn: (e: unknown) => void) { listeners.set(type, [...(listeners.get(type) ?? []), fn]) },
        removeEventListener(type: string, fn: (e: unknown) => void) { listeners.set(type, (listeners.get(type) ?? []).filter((f) => f !== fn)) },
        querySelectorAll() { return [] },
      }
      const history = { state: null as unknown, pushState(s: unknown) { history.state = s }, replaceState(s: unknown) { history.state = s } }
      const location = { href: 'http://atlas.test/', pathname: '/', search: '' }
      const fetchStub = (async () => {
        fetches++
        return new Response(encodeLite({
          route: 'routes/blog/[slug]', url: '/blog/pf', params: { slug: 'pf' },
          data: { title: 'Prefetched', author: 'Ada', body: 'x' },
        }), { headers: { 'content-type': 'application/oxide+odf' } })
      }) as typeof fetch
      const updates: Array<ClientInput> = []
      const router = createRouter({
        adapter: { update(input) { updates.push(input) } },
        manifest: { routes: {} },
        doc: doc,
        history: history,
        location: location,
        fetch: fetchStub,
      })
      const dispose = router.attach()
      router.prefetch('/blog/pf')
      await new Promise((r) => setTimeout(r, 20))
      assert(fetches === 1, 'prefetch issued exactly one /__data fetch')
      await router.goto('/blog/pf')
      assert(fetches === 1, 'goto reused the prefetched data (no second fetch)')
      assert(updates.length === 1, 'goto still dispatched adapter.update')
      dispose()
      return 'prefetch → cache hit'
    },
  },
  {
    id: 'typed-search-parseSearch',
    name: 'typed-search: parseSearch validates through the Standard Schema contract (V2-E02)',
    fn: async () => {
      const schema: StandardSchemaV1Like<Record<string, string>, { page: number }> = {
        '~standard': {
          validate(value) {
            const pageRaw = value.page ?? '1'
            const page = Number(pageRaw)
            if (!Number.isFinite(page)) {
              return { issues: [{ message: 'page is not a number' }] }
            }
            return { value: { page } }
          },
        },
      }
      const ok = await parseSearch(schema, new URLSearchParams('?page=3'))
      assert(ok.ok === true, 'a valid query validates')
      if (!ok.ok) throw new Error('unreachable')
      deepEqual(ok.search, { page: 3 }, 'the validated output rides `search`')
      assert(ok.corrected === undefined, "a String()-equal coercion ('3' → 3) is not a redirect")
      const defaulted = await parseSearch(schema, new URLSearchParams(''))
      assert(defaulted.ok === true, 'a missing key validates through the default')
      if (!defaulted.ok) throw new Error('unreachable')
      deepEqual(defaulted.search, { page: 1 }, 'the default applied')
      assert(defaulted.corrected === 'page=1', 'the changed value rides the corrected query')
      const bad = await parseSearch(schema, new URLSearchParams('?page=NaN'))
      deepEqual(
        bad,
        { ok: false, code: 'OX-SRC-001', issues: [{ message: 'page is not a number' }] },
        'the refusal carries OX-SRC-001 + the schema issues verbatim',
      )
      return 'validate / default / OX-SRC-001'
    },
  },
  {
    id: 'mixed-islands-registry',
    name: 'islands: the mixed registry hydrates by framework and refuses unknown islands (V2-F01)',
    fn: async (c) => {
      const { adapter, opts, name, render } = c
      const html = await render({ ...atlas.islands })
      const hostMatch = /<ox-island[^>]*>[\s\S]*?<\/ox-island>/.exec(html)
      if (hostMatch === null) throw new Error('the rendered islands markup carries an ox-island host')
      const hostMarkup = mustEl(hostMatch, 0)
      const islandName = /data-ox-island='([^']+)'/.exec(hostMarkup)?.[1]
      const chunk = /data-ox-chunk='([^']+)'/.exec(hostMarkup)?.[1]
      if (islandName === undefined || chunk === undefined) {
        throw new Error('the host carries its name + chunk')
      }
      const dom = createFakeDom(
        `<body>${hostMarkup}<ox-island data-ox-island="ghost" data-ox-chunk="ghost" data-ox-strategy="load"></ox-island></body>`,
      )
      const hosts = dom.doc.querySelectorAll('ox-island')
      const live = mustEl(hosts, 0)
      const ghost = mustEl(hosts, 1)
      const before = live.innerHTML
      let dispatched = 0
      const clientAdapter: IslandsAdapter = {
        hydrateIsland: (el, mod, props) => {
          dispatched++
          return adapter.hydrateIsland!(el as unknown as Element, mod, props)
        },
      }
      const mod = opts.islandChunks?.[chunk]
      assert(mod, `island chunk '${chunk}' resolvable`)
      const dispose = hydrateMixedIslands(
        {
          adapters: { [name]: async () => ({ clientAdapter }) },
          islands: { [islandName]: { fw: name, load: async () => mod } },
        },
        { doc: dom.doc },
      )
      await tick()
      assert(dispatched === 1, 'the mixed registry dispatched into the named framework adapter')
      assert(live.innerHTML === before, 'hydration renders identical markup')
      assert(ghost.getAttribute('data-ox-hydrated') === 'error', 'an unknown island marks an error, never a wrong hydration')
      assert((ghost.getAttribute('data-ox-error') ?? '').includes('unknown island ghost'), 'the error names the island')
      dispose()
      return `mixed registry ok (fw=${name})`
    },
  },
  {
    id: 'tt-policy',
    name: 'tt: the oxide policy registers once per realm and falls back to identity (V2-E04)',
    fn: () => {
      const html = tt.createHTML('<p>atlas</p>')
      assert(html === '<p>atlas</p>', 'the identity fallback passes the markup through')
      const handle = (globalThis as { __oxide_tt?: { createHTML(s: string): string } }).__oxide_tt
      assert(handle !== undefined, 'the realm-wide __oxide_tt handle is installed')
      assert(handle!.createHTML('<b>x</b>') === '<b>x</b>', 'the handle is the same policy surface the swapper reads')
      return 'identity fallback + realm handle'
    },
  },
  {
    id: 'search-static-matcher',
    name: 'search: the static matcher rides the server arithmetic verbatim (V2-F09)',
    fn: async () => {
      const docs: StaticDoc[] = [
        { id: 'd0', url: '/alpha', title: 'Alpha Router', excerpt: 'the router contract', tags: ['docs'] },
        { id: 'd1', url: '/beta', title: 'Beta Actions', excerpt: 'actions and enhance', tags: ['guide'] },
        { id: 'd2', url: '/gamma', title: 'Alpha Islands', excerpt: 'islands everywhere', tags: ['docs'] },
      ]
      const index: StaticIndex = { docs, postings: { router: [0], islands: [2] } }
      deepEqual(await search('   '), { total: 0, hits: [] }, 'an empty query answers locally without a fetch')
      const res = await search('alpha', { staticIndex: index })
      assert(res.total === 2, `both title-prefix docs scored: ${res.total}`)
      deepEqual(res.hits.map((h) => h.id), ['d0', 'd2'], 'the doc-order tiebreak holds')
      assert(mustEl(res.hits, 0).score === 3, 'the title prefix arm scores 3')
      const postings = await search('router', { staticIndex: index })
      deepEqual(postings.hits.map((h) => h.id), ['d0'], 'a postings hit rides the body boost')
      const capped = await search('alpha', { staticIndex: index, limit: 1 })
      assert(capped.hits.length === 1, 'the limit takes')
      assert(capped.total === 2, 'total counts pre-limit')
      const tagged = await search('alpha', { staticIndex: index, limit: 1, tag: 'guide' })
      assert(tagged.total === 2 && tagged.hits.length === 0, 'the tag filter rides after the take')
      return 'postings / prefix / tiebreak / limit+tag quirk'
    },
  },
]

// ---------------------------------------------------------------------------
// The suite — backward-compat surface for `conformance.test.ts`. Runs every
// `V01_CHECKS` entry through the same `check()` shape the v0.1 guard expects.
// ---------------------------------------------------------------------------

/** Build the `CheckCtx` the v0.1 checks close over from the public suite
 *  args (the registry's `RunContext` maps onto this same shape). */
export function buildCheckCtx(adapter: Adapter, opts: SuiteOptions): CheckCtx {
  const name = adapter.name
  const marker = MARKERS[name] ?? { root: /data-ox/ }
  const render = async (r: AtlasRoute): Promise<string> => (await drain(adapter.render(asRenderInput(r)))).html
  return { adapter, opts, name, marker, render }
}

/**
 * Run the full v0.1 assertion set against one adapter (§22). ~29 assertions;
 * the same set runs for every adapter so a regression anywhere blocks.
 */
export async function runSuite(adapter: Adapter, opts: SuiteOptions = {}): Promise<Assertion[]> {
  const c = buildCheckCtx(adapter, opts)
  const results: Assertion[] = []
  for (const { name, fn } of V01_CHECKS) {
    try {
      const detail = await fn(c)
      results.push({ name, pass: true, detail })
    } catch (err) {
      results.push({ name, pass: false, detail: err instanceof Error ? err.message : String(err) })
    }
  }
  return results
}
