// Oxide client boot (§10.3). The generated per-project boot entry
// (`.oxide/island-boot.mjs`, written by `oxide build`) imports this module,
// registers the framework adapter, and then calls `boot()`.
//
// This module MUST be import-safe in the SSR / config-loader environment:
// `@oxide/react` re-exports it, and `oxide.config.ts` imports `@oxide/react`
// for its adapter factory — so this file gets evaluated in the Node worker
// where `window` and `document` do not exist. Everything touching the DOM
// is behind a runtime guard; the module has no top-level side effects.

import { hydrateIslands, hydrateMixedIslands, type IslandsOptions, type MixedIslandRegistry } from './islands.ts'
import { createRouter } from './router.ts'
import { prefetchAdvertised, startLearnedPrefetch } from './prefetch.ts'
import { connectLive } from './live.ts'
import { decodeOdf } from './odf-decode.ts'
import { fromBase64 } from '../bytes.ts'
import { loadScripts } from './scripts.ts'
import { setRouteComponentSource, isParamSegment, type ClientManifestLike } from './route-manifest.ts'
// §V2-E04: the boot defines the realm's Trusted Types policy once — the
// side-effect import creates the `oxide` policy and registers
// `globalThis.__oxide_tt` before any sink runs.
import './tt.ts'
import { attachDeferGlue, type DeferGlue } from './defer-glue.ts'
import { connectHmr, scheduleStashRestore } from './hmr.ts'
import { mountCostOverlay } from './cost-overlay.ts'
import { startReplay } from './replay.ts'
import type { FrameworkAdapter } from '../types.ts'
import { loadMessages, setMessageLocales } from './messages.ts'
import { onSwFlushMessage } from './outbox.ts'
// Side-effect import: installs `globalThis.__oxide_hmr__` in
// the browser so any module that reads `import.meta.hot` (including
// files served by the native ESM dev server) sees a live handle. A
// no-op in Node (SSR / config loader).
import './hot.ts'

interface BootState {
  adapter?: FrameworkAdapter
  loadChunk: (chunk: string) => Promise<unknown>
  /** One-shot: the next chunk load cache-busts its URL (`?t=…`). Set by
   *  the component-HMR replay (`__oxide_on_module_updated`) so a TRANSITIVE
   *  edit (a child component changed, the page module did not) re-imports
   *  the page module instead of the browser-cached instance whose import
   *  binding still points at the stale child. Cleared by the loader that
   *  consumes it. */
  bustNextChunk?: boolean
  /** §V2-F01: the mixed registry when the entry hands one over — the
   *  boot scan dispatches each island through its own framework. */
  mixed?: MixedIslandRegistry
}

interface BootWindow extends Window {
  __oxideBoot?: BootState
  __oxideRegisterAdapter?: (adapter: FrameworkAdapter, loadChunk: BootState['loadChunk']) => void
  __oxideBootRun?: () => void
  /** §V2-F03: the hydration-bootstrap payload. `interactionReplay: false`
   *  (from `oxide.config.ts`) disables the pre-hydration interaction
   *  capture; absent/true keeps it on (the default). */
  __oxide?: { interactionReplay?: boolean; search?: 'server' | 'static' }
}

/** A `Window` shaped object, or `undefined` in a non-browser environment. */
function maybeWindow(): BootWindow | undefined {
  const g = globalThis as { window?: BootWindow }
  return g.window
}

/**
 * Install the boot runtime on `window` if it isn't already there. Idempotent
 * across duplicate module evaluations (bundler dedup failure, SPA reimport).
 * No-op outside the browser.
 */
function ensureInstalled(w: BootWindow): void {
  if (w.__oxideRegisterAdapter) return
  w.__oxideBoot = {
    loadChunk: async (chunk) => {
      // HMR: a component module the dev runtime just re-imported is
      // recorded under its ORIGINAL url (`__oxide_hmr__.getFreshModule`).
      // Prefer it over `import(chunk)` — the browser's ESM cache would
      // hand back the stale instance for the un-busted URL and the
      // re-render after an edit would render the OLD component.
      const hmr = (globalThis as {
        __oxide_hmr__?: { getFreshModule?: (u: string) => unknown }
      }).__oxide_hmr__
      const fresh = hmr?.getFreshModule?.(chunk)
      if (fresh !== undefined) return fresh
      // §3.10: catch so an outage leaves a log, not a page-level rejection.
      try {
        const sep = chunk.includes('?') ? '&' : '?'
        const state = w.__oxideBoot
        const url =
          state?.bustNextChunk === true
            ? ((state.bustNextChunk = false), `${chunk}${sep}t=${Date.now()}`)
            : chunk
        return await import(/* @vite-ignore */ url)
      } catch (e) {
        console.error?.('[oxide] chunk load failed; deferred', chunk, e)
        return undefined
      }
    },
  }
  w.__oxideRegisterAdapter = (adapter, loadChunk) => {
    const state = w.__oxideBoot
    if (!state) return
    state.adapter = adapter
    state.loadChunk = loadChunk
  }
  w.__oxideBootRun = () => {
    const state = w.__oxideBoot
    if (!state?.adapter) return
    const doc = (globalThis as { document?: Document }).document
    if (!doc) return
    // Narrowed once here: property narrowing does not survive into the
    // `startIslands` closure below, so the adapter is captured in a
    // local (otherwise `state.adapter` reverts to `FrameworkAdapter |
    // undefined` inside the closure).
    const adapter = state.adapter
    // §V2-F03: the capture must be live BEFORE any island hydrates — the
    // island scan below starts once the root hydration settles (§10.3).
    // `interactionReplay: false` (hydration bootstrap / oxide.config.ts) opts out; startReplay is
    // idempotent per document, so a re-run never double-installs.
    if (w.__oxide?.interactionReplay !== false) startReplay(doc)
    // §10.3: same settlement gate as `bootWithRouter` (b) — the scan
    // starts only after the page root's hydration has committed, when
    // the adapter provides the signal. A hand-written entry that calls
    // `boot()` on an SSR page has the same race as the router path;
    // pages with no hydrated root resolve the signal immediately (the
    // adapter's `whenHydrated` falls back to a resolved promise), so
    // the scan is not delayed there.
    const startIslands = (): void => {
      // §V2-F01: a mixed registry dispatches every island through its
      // own framework's adapter; the single-adapter path is unchanged.
      if (state.mixed) {
        hydrateMixedIslands(state.mixed, { doc })
      } else {
        const opts: IslandsOptions = {
          doc,
          adapter,
          loadChunk: state.loadChunk,
        }
        hydrateIslands(opts)
      }
      // §16.6: schedule server-rendered `<Script>` placeholders by strategy.
      loadScripts({ doc })
    }
    const when = adapter.whenHydrated
    if (typeof when === 'function') {
      when().then(startIslands, (e) => {
        console.error?.('oxide: root hydration signal failed; starting islands anyway', e)
        startIslands()
      })
    } else {
      startIslands()
    }
  }
}

/**
 * Register an adapter and its chunk loader, then run the island scan. The
 * generated boot entry calls this after its static imports have resolved.
 * Safe to call multiple times: the scan is idempotent because each
 * `<ox-island>` host carries a `data-ox-hydrated` guard after its first
 * hydration attempt.
 *
 * Runs synchronously if the document is already interactive; otherwise
 * waits for `DOMContentLoaded`.
 */
export function boot(): void {
  const w = maybeWindow()
  if (!w) return
  ensureInstalled(w)
  const run = w.__oxideBootRun
  if (typeof run !== 'function') return
  const doc = (globalThis as { document?: Document }).document
  if (!doc) return
  // §16 / §16.4: warm the active locale's catalog. `<html lang>` is now
  // emitted from the resolved locale, so this loads the matching catalog
  // instead of always falling back to `en`. Fire-and-forget: `t()` returns
  // the key until the catalog lands, which is the documented degradation.
  void loadMessages()
  if (doc.readyState === 'loading') {
    doc.addEventListener('DOMContentLoaded', run, { once: true })
  } else {
    run()
  }
}

/**
 * Boot the client router (§8.4): hydrate the SSR root from `window.__oxide`,
 * then attach `createRouter` so same-origin link clicks navigate via
 * `/__data` instead of a full page load.
 *
 * Guarded and idempotent:
 * - no `document` → no-op;
 * - no `window.__oxide` → islands + scripts only, no router (plain anchors);
 * - `window.__oxide` with `#root` → full mode: hydrate the root, islands,
 *   then the router. A hydration FAILURE leaves the SSR markup untouched and
 *   does NOT attach the router (the adapters' `update` would no-op and the
 *   URL would change without a DOM swap — worse than plain anchors);
 * - `window.__oxide` WITHOUT `#root` → router-only mode: nothing to
 *   hydrate, but the page still gets the loading overlays (§8.4), the defer
 *   glue (§7.1/§9.2), manifest-driven chunk preloading (§6.4) and the
 *   `ox:data` HMR path (§13.3). The adapters' `update` calls no-op without
 *   a mounted root.
 * - `data` in `window.__oxide` is base64 ODF, decoded via `decodeOdf`; a
 *   decode failure falls back to the raw string rather than throwing.
 *
 * Returns a disposer (the router's `dispose` + boot glue teardown), or a
 * no-op.
 */

/** The minimum adapter surface `bootWithRouter` needs. A superset of what
 *  `IslandsAdapter` and `RouterOptions.adapter` require: `hydrate` for the
 *  root, `update` for the router, optional `hydrateIsland`/`renderLoading`
 *  for the island and loading paths. The full `FrameworkAdapter` satisfies
 *  this structurally — adapter authors keep using `FrameworkAdapter`, and
 *  test fixtures only need the fields they actually exercise. */
export type BootAdapter =
  & Pick<FrameworkAdapter, 'hydrate' | 'update'>
  & Partial<Pick<FrameworkAdapter, 'hydrateIsland' | 'renderLoading' | 'whenHydrated'>>

export function bootWithRouter(
  adapter: BootAdapter,
  opts: {
    doc?: Document
    /**
     * §8.4 loading boundaries: route-pattern → loading component map. Keys
     * are absolute paths whose segments may be `[name]` / `:name` tokens for
     * dynamic segments (`/blog/[slug]`), emitted by the boot entry from each
     * `loading.tsx`'s route directory. On a client navigation the longest
     * matching key (most matching segments; a key may cover the routes below
     * it) wins and `adapter.renderLoading` paints it into an overlay until
     * the tree swaps. Absent (or a framework without `renderLoading`) → no
     * loading boundary; the router still fires the hooks, they are just
     * no-ops here.
     */
    loading?: Record<string, unknown>
    /**
     * §6.4 manifest-driven chunk preloading + §8.4/§10.3 real component
     * resolution: the wire shape of `/client/client.manifest.json`
     * (`{ buildId, routes: { [routeId]: { entry_chunk, preload, css } } }`).
     * The router warms a route's chunks in parallel with the `/__data`
     * fetch, and the manifest is registered as the adapters'
     * {@link setRouteComponentSource | component source} so `update()`
     * renders the route's REAL page component instead of the IR registry.
     * Absent → data-only prefetch and the IR fallback.
     */
    clientBase?: string
    manifest?: ClientManifestLike & {
      /**
       * §16.4: the locales this build emitted catalogs for. Absent when the
       * project has no i18n — `setMessageLocales(undefined)` then leaves the
       * fetch enabled (the pre-existing behaviour); an empty array would too,
       * so the CLI omits the field rather than sending `[]`.
       */
      i18n_locales?: string[]
    }
  } = {},
): () => void {
  const doc = opts.doc ?? (globalThis as { document?: Document }).document
  if (!doc) return () => {}
  // §16.4: the manifest says whether this build emitted any message
  // catalogs. Registering it before the first `loadMessages` is what stops a
  // non-i18n app from fetching a catalog that cannot exist (a guaranteed 404
  // and a console error).
  // §16.4: a *present* manifest without `i18n_locales` means the build
  // emitted no catalogs — skip the fetch. No manifest at all (dev, a test)
  // leaves the decision to the caller, which is the pre-existing behaviour.
  setMessageLocales(
    opts.manifest === undefined ? undefined : (opts.manifest.i18n_locales ?? []),
  )
  void loadMessages()
  const w = globalThis as {
    __oxide?: {
      route?: string
      data?: string
      layouts?: string[]
      interactionReplay?: boolean
      live?: boolean
    }
    __oxideBoot?: BootState
    location?: { pathname: string; search: string }
  }

  // Component-HMR (Vue/Solid/Svelte): after an `update` entry re-imports a
  // module, the page must re-render with the FRESH component — there is no
  // React Refresh accept path to do it. The HMR runtime calls
  // `__oxide_on_module_updated(url)` after every completed `reloadModule`;
  // this hook replays the LAST known input through `adapter.update`, which
  // resolves the route's component through `componentFor` → `loadChunk` —
  // and `loadChunk` prefers the fresh module recorded by the HMR runtime.
  // React is excluded: its capability is `refresh`, the accept callback
  // already patched the tree in place, and a replay `update` would remount
  // and destroy the state the React Refresh path preserves.
  //
  // `lastInput` is the input to replay: the hydration input (route, url,
  // params, data, layouts) at boot, then whatever the last `ox:data`
  // (loader HMR) or navigation delivered. Without it a replay would need
  // another `/__data` fetch — the page already HAS the data.
  let lastInput:
    | Parameters<NonNullable<BootAdapter['update']>>[number]
    | undefined

  // §V2-F05: the live-loader lifecycle. The router's in-place data update
  // is the same `adapter.update` a navigation uses — the SSE stream's
  // decoded envelope IS a ClientInput (route/url/params/data/deferred/
  // locale/layouts), so the apply hook feeds it straight through. The
  // connection follows the CURRENT input: opened after hydration when the
  // bootstrap advertised `live: true`, re-opened when a navigation lands
  // on a live route (the /__data envelope's `live` flag rides the input),
  // closed on navigation away — every update flows through the wrapped
  // `adapter.update` below, which is the sync point.
  let disposeLive: (() => void) | undefined
  let liveRoute: string | undefined
  const livePathOf = (input: { url?: string; route?: string }): string | undefined => {
    const raw = typeof input.url === 'string' && input.url.length > 0 ? input.url : input.route
    if (typeof raw !== 'string' || raw.length === 0) return undefined
    return raw.split(/[?#]/)[0] || '/'
  }
  const applyLive = (data: unknown): void => {
    try {
      adapter.update(data as Parameters<NonNullable<BootAdapter['update']>>[number])
    } catch (err) {
      console.warn?.('oxide: live update threw', err)
    }
  }
  const syncLive = (input: { route?: string; url?: string; live?: boolean }): void => {
    const path = livePathOf(input)
    if (input.live === true && path !== undefined) {
      if (liveRoute !== path) {
        disposeLive?.()
        disposeLive = undefined
        disposeLive = connectLive(path, applyLive)
        liveRoute = path
      }
      return
    }
    if (liveRoute !== undefined) {
      disposeLive?.()
      disposeLive = undefined
      liveRoute = undefined
    }
  }
  const onModuleUpdated = (url: string): void => {
    const caps = (
      adapter as { capabilities?: { hmr?: string } }
    ).capabilities
    if (caps?.hmr === 'refresh') return
    // §V2-E01: the framework's own HMR runtime already applied this update
    // IN PLACE (the Vue compile step's emission marks the URL after
    // `__VUE_HMR_RUNTIME__.reload` via the accept callback — the accept fires
    // BEFORE this hook). A replayed `update` would remount the route and
    // destroy the state the framework refresh preserved — the same exclusion
    // the `refresh` capability above gets for React, now per-URL for the
    // component frameworks.
    const inPlace = (
      globalThis as {
        __oxide_hmr__?: { wasRefreshedInPlace?: (u: string) => boolean }
      }
    ).__oxide_hmr__
    if (url && inPlace?.wasRefreshedInPlace?.(url) === true) return
    if (lastInput === undefined) return
    // The replay re-renders through `componentFor` → `loadChunk(pageUrl)`.
    // When the EDITED module is a transitive child (not the page itself),
    // the fresh-module map has no entry for the page URL and a plain
    // import returns the cached page instance bound to the stale child —
    // bust the next chunk load so the page re-executes and its (server-
    // rewritten, versioned) imports resolve the fresh child.
    const bw = maybeWindow()
    if (bw?.__oxideBoot) bw.__oxideBoot.bustNextChunk = true
    try {
      adapter.update(lastInput)
    } catch (e) {
      console.warn?.('oxide: HMR re-render failed for', url, e)
    }
  }
  ;(globalThis as { __oxide_on_module_updated?: (url: string) => void }).__oxide_on_module_updated =
    onModuleUpdated

  const loadChunk =
    w.__oxideBoot?.loadChunk ??
    (async (c: string) => {
      // Same fresh-module preference as `ensureInstalled`'s loader (the
      // fallback path when the boot runtime was not installed before this
      // call). See the comment there.
      const hmr = (globalThis as {
        __oxide_hmr__?: { getFreshModule?: (u: string) => unknown }
      }).__oxide_hmr__
      const fresh = hmr?.getFreshModule?.(c)
      if (fresh !== undefined) return fresh
      try {
        const sep = c.includes('?') ? '&' : '?'
        const state = w.__oxideBoot
        const url =
          state?.bustNextChunk === true
            ? ((state.bustNextChunk = false), `${c}${sep}t=${Date.now()}`)
            : c
        return await import(/* @vite-ignore */ url)
      } catch (e) {
        console.error?.('[oxide] chunk load failed (fallback); deferred', c, e)
        return undefined
      }
    })

  // §6.4 + §8.4/§10.3: register the manifest + chunk loader BEFORE the root
  // hydrates so every adapter's hydrate()/mount()/update() resolves REAL
  // page components through `componentFor` (route-manifest.ts) instead of
  // the IR Atlas registry. No manifest (dev server, static export without
  // one) → the adapters stay on the IR fallback, unchanged.
  setRouteComponentSource(opts.manifest ? { manifest: opts.manifest, loadChunk } : undefined)

  const payload = w.__oxide

  // §V2-F03: the capture must be live BEFORE any island hydrates — the
  // island scan runs in the microtask below, and hydration itself can
  // replace content. Started for every page (payload or not: islands
  // hydrate without one too). `interactionReplay: false` on the payload
  // (hydration bootstrap / oxide.config.ts) opts out; capture is
  // page-lifetime glue (like loadScripts), NOT torn down by the returned
  // disposer. `startReplay` is idempotent per document.
  if (payload?.interactionReplay !== false) startReplay(doc)

  // (a) Root hydration — the router-independent part of boot. On a click the
  // router calls `adapter.update(input)`, which on the client side resolves
  // to the module-level `active?.update(input)` in each adapter's
  // `hydrate.ts` — and `active` is only set by `hydrate()` or `mount()`.
  // Without hydration the real-render path still works from `update()`
  // itself (it mounts into `#root` through the manifest), but the IR-only
  // path needs the handle, so a failed hydration still skips router
  // attachment below (the URL must never change without a DOM swap).
  //
  // Root hydration does NOT rewrite `#root.innerHTML` when the SSR markup is
  // already present, so `<ox-island>` hosts survive and the island scan
  // below still finds them.
  let hydratedRoot = false
  const root = doc.getElementById?.('root')
  let payloadData: unknown
  if (root && payload) {
    let data: unknown = {}
    // §8.2: the ODF envelope carries `{ route, params, data, layouts }`. The
    // `layouts` field is required to build the same component tree the
    // server rendered (`<RootLayout><Page/></RootLayout>`) — without it
    // React reports a mismatch (#418) on the server markup.
    let decoded: Record<string, unknown> | undefined
    if (typeof payload.data === 'string' && payload.data.length > 0) {
      try {
        // P-24: one shared chunked/native decoder, not a per-byte loop.
        decoded = decodeOdf(fromBase64(payload.data)) as Record<string, unknown>
        data = decoded && typeof decoded === 'object' && 'data' in decoded ? decoded.data : decoded
      } catch (e) {
        // Not fatal: the page still hydrates with empty data; navigation works.
        console.warn?.('oxide: window.__oxide.data decode failed; hydrating with {}', e)
      }
    }
    payloadData = data
    const odfLayouts =
      decoded && Array.isArray((decoded as { layouts?: unknown }).layouts)
        ? ((decoded as { layouts?: unknown }).layouts as string[])
        : []
    const jsLayouts = Array.isArray((payload as { layouts?: unknown }).layouts)
      ? ((payload as { layouts?: unknown }).layouts as string[])
      : []
    const layouts = odfLayouts.length > 0 ? odfLayouts : jsLayouts
    const input = {
      route: payload.route ?? '/',
      url: (w.location?.pathname ?? '/') + (w.location?.search ?? ''),
      params: {} as Record<string, string>,
      data,
      layouts,
      ...(payload.live ? { live: true } : {}),
    }
    // The replay input for component-HMR re-renders (see onModuleUpdated).
    // Set BEFORE hydrate so an edit that arrives during boot still has a
    // valid input to replay.
    lastInput = input
    try {
      adapter.hydrate(root, input)
      hydratedRoot = true
    } catch (e) {
      console.error?.('oxide: root hydration failed; SPA router not attached', e)
    }
    // §V2-F05: the hydration-time connection. The bootstrap advertised
    // `live: true` for this route; the stream closes when a navigation
    // updates through the wrapped adapter below.
    syncLive(input)
  }

  // (b) Islands + deferred scripts — the same work `boot()` did, so
  //     `bootWithRouter` is a strict superset. A page with no `#root` /
  //     `window.__oxide` (pure SPA, or non-SSR HTML) still gets island
  //     hydration here.
  //
  // §10.3: the island scan starts ONLY after the page root's hydration
  // has SETTLED (adapter.whenHydrated) — never on a timer. The old code
  // deferred the scan by one microtask so `hydrateRoot()` would "run
  // first", but the real-React path defers the `hydrateRoot` call itself
  // behind async chunk loads (`componentFor` + `load()` in the React
  // adapter's hydrate chain): on a warm module cache the island's
  // `createRoot(host).render()` committed inside `<ox-island>` BEFORE
  // hydration reached the host, and React 19 threw "Hydration failed
  // because the server rendered HTML didn't match the client" on every
  // fresh load. `hydrateIslands()` also injects `data-ox-hydrated` into
  // the DOM, which alone breaks hydration if it lands first. The
  // adapter's signal fires from a passive effect — i.e. after the
  // hydration COMMIT — so the ordering no longer depends on chunk timing
  // at all. Adapters without the signal keep the microtask deferral.
  const startIslands = (): void => {
    hydrateIslands({ doc, adapter, loadChunk })
    loadScripts({ doc })
  }
  try {
    if (typeof adapter.whenHydrated === 'function') {
      adapter.whenHydrated().then(startIslands, (e) => {
        // A failed signal must never hang the scan: start anyway (the
        // degraded pre-signal behavior) and say so.
        console.error?.('oxide: root hydration signal failed; starting islands anyway', e)
        startIslands()
      })
    } else {
      Promise.resolve().then(startIslands)
    }
  } catch (e) {
    console.error?.('oxide: island hydration failed', e)
  }

  // (c) Router attach — gated on the PAYLOAD, not the root (§8.4): a page
  //     with `window.__oxide` but no `#root` still gets loading overlays,
  //     the defer glue, manifest preloading and nav data (router-only
  //     mode). A hydration FAILURE with a root present is the one state
  //     that still skips attachment: `adapter.update` would no-op and the
  //     URL would change without a DOM swap.
  const hasPayload = payload !== undefined && payload !== null
  if (!hasPayload) return () => {}
  const routerOnly = !hydratedRoot
  if (routerOnly && root) return () => {}

  // (c.1) §7.1 / §9.2 boot-path glue init (router-only mode): the adapter's
  //       hydrate/update hooks never ran, so nothing wired the payload's
  //       `{__deferred: id}` markers or resolved the injected
  //       `<script type="application/oxide-deferred">`. Attach the core
  //       glue here so deferred boundaries resolve without islands or a
  //       page root.
  // §13.3: wire the dev-server HMR WebSocket when this module was served
  // by `oxide dev` in ESM mode. Detection is structural: only the ESM dev
  // path serves a module script from `/@boot/` or `/@prebundle/` — a
  // production build's boot chunk comes from `/client/`. In non-dev, no
  // WebSocket is opened.
  {
    const w = maybeWindow()
    const doc = w?.document
    if (doc) {
      const scripts = doc.querySelectorAll('script[type="module"]')
      let isEsmDev = false
      for (let i = 0; i < scripts.length; i++) {
        const src = scripts[i]?.getAttribute?.('src') ?? ''
        if (src.includes('/@boot/') || src.includes('/@prebundle/')) {
          isEsmDev = true
          break
        }
      }
      if (isEsmDev) {
        // V2-E01 phase 4: a `keep`-verdict update that fell back to a full
        // reload stashed the DOM form state in `sessionStorage` before the
        // page went away. Restore (and clear) it once the tree is up — only
        // on the ESM dev path, where the stash can exist. Best-effort and
        // silent: a failed restore is a degraded HMR, not a broken boot.
        scheduleStashRestore(doc)
        try {
          connectHmr()
        } catch (e) {
          console.warn?.('oxide: HMR websocket failed to open', e)
        }
        // V2-F17: the component-cost dev overlay (`?ox-cost` or Alt+Shift+O)
        // rides the same ESM-dev-only gate as HMR — production never mounts
        // it, and a failed mount is a degraded dev tool, not a broken boot.
        try {
          mountCostOverlay()
        } catch (e) {
          console.warn?.('oxide: cost overlay failed to mount', e)
        }
      }
    }
  }

  let bootGlue: DeferGlue | undefined
  if (routerOnly) {
    try {
      bootGlue = attachDeferGlue({ doc })
      if (payloadData !== undefined) bootGlue.wire(payloadData)
    } catch (e) {
      console.warn?.('oxide: boot defer glue failed', e)
      bootGlue = undefined
    }
  }

  // §8.4 loading boundaries: on nav start, find the longest matching loading
  // key and paint that component into an overlay div; on nav end, tear
  // the overlay down (right before the tree swap).
  //
  // KEY MATCHER (§8.4, the contract the CLI's boot entry documents): a key
  // is an absolute path whose segments may be `[name]` / `:name` tokens. A
  // literal key segment must equal the URL segment; a param key segment
  // matches exactly ONE non-empty URL segment; a key that is a proper
  // PREFIX of the URL matches too (a layout-level `loading.tsx` covers the
  // routes below it). The longest key (most matching segments) wins, ties
  // resolved to the key with more literal segments. Trailing slashes are
  // normalized on both sides (same behavior as the router's own loader);
  // the root key `/` matches every URL with the lowest priority.
  function findLoading(url: string): unknown {
    const map = opts.loading
    if (!map) return undefined
    // Strip query/hash and split into non-empty segments (`/blog/x` →
    // `['blog', 'x']`, `/` → `[]`).
    const urlSegs = (url.split(/[?#]/, 1)[0] || '/').split('/').filter((s) => s.length > 0)
    let bestKey: string | undefined
    let bestSegs = -1
    let bestStatic = -1
    for (const key of Object.keys(map)) {
      const keySegs = ((key || '/').replace(/\/+$/, '') || '/')
        .split('/')
        .filter((s) => s.length > 0)
      // A key longer than the URL can never match (prefix semantics).
      if (keySegs.length > urlSegs.length) continue
      let ok = true
      let staticCount = 0
      for (let i = 0; i < keySegs.length; i++) {
        const k = keySegs[i]
        const u = urlSegs[i]
        if (k === undefined || u === undefined) { ok = false; break }
        if (isParamSegment(k)) {
          if (u.length === 0) { ok = false; break }
          continue
        }
        if (k !== urlSegs[i]) { ok = false; break }
        staticCount++
      }
      if (!ok) continue
      if (
        keySegs.length > bestSegs ||
        (keySegs.length === bestSegs && staticCount > bestStatic)
      ) {
        bestKey = key
        bestSegs = keySegs.length
        bestStatic = staticCount
      }
    }
    return bestKey !== undefined ? map[bestKey] : undefined
  }

  let loadingDispose: (() => void) | undefined
  let loadingOverlay: HTMLElement | undefined

  const onNavigateStart = (url: string): void => {
    // V2-F13: a navigation starts — cancel the learned prefetcher's
    // in-flight work first (the spec's cancel-on-navigation).
    try {
      navCancel?.()
    } catch {
      // a cancel hook must never break the navigation
    }
    if (typeof adapter.renderLoading !== 'function') return
    const Component = findLoading(url)
    if (Component === undefined) return
    // A dedicated overlay layer so the loading component does not collide
    // with the SSR root's own markup; removed on nav end.
    const overlay = doc.createElement('div')
    overlay.setAttribute('data-ox-loading', '')
    ;(doc.body ?? doc.documentElement)?.appendChild(overlay)
    loadingOverlay = overlay
    try {
      loadingDispose = adapter.renderLoading(overlay, { url, route: url, params: {}, data: {} }, Component)
    } catch (e) {
      console.warn?.('oxide: renderLoading threw', e)
      overlay.remove()
      loadingOverlay = undefined
    }
  }
  const onNavigateEnd = (): void => {
    try {
      loadingDispose?.()
    } catch {
      // A disposer that throws must not block navigation.
    }
    loadingDispose = undefined
    loadingOverlay?.remove()
    loadingOverlay = undefined
  }

  // §13.3: the inline dev HMR client dispatches `ox:data` on the document
  // with `detail: { route, odf }`, where `odf` is base64 ODF (the same format
  // `/__data` returns). A caller may also dispatch `detail: { input }` with a
  // complete `ClientInput`. Both shapes feed the same `adapter.update` path a
  // navigation uses, so a loader edit re-renders the page in place.
  const onData = async (e: Event): Promise<void> => {
    const detail = (e as CustomEvent<{ input?: unknown; route?: string; odf?: string }>).detail
    if (!detail || typeof detail !== 'object') return

    let input:
      | { route: string; url: string; params: Record<string, string | string[]>; data: unknown }
      | undefined

    if ('input' in detail && detail.input) {
      // Whole-input shape: caller already built a ClientInput.
      const i = detail.input as {
        route?: unknown
        url?: unknown
        params?: unknown
        data?: unknown
      }
      if (typeof i.route !== 'string') return
      input = {
        route: i.route,
        url: typeof i.url === 'string' ? i.url : (globalThis as { location?: { href: string } }).location?.href ?? '/',
        params: (i.params as Record<string, string | string[]>) ?? {},
        data: i.data,
      }
    } else if (typeof detail.odf === 'string' && detail.odf.length > 0) {
      // Inline HMR shape: `{ route, odf }` with base64 ODF.
      let data: unknown
      try {
        // P-24: shared decoder (see the hydration path above).
        const decoded = decodeOdf(fromBase64(detail.odf)) as Record<string, unknown>
        // The ODF envelope is `{ route, url, params, data }`; unwrap `data`.
        data = decoded && typeof decoded === 'object' && 'data' in decoded ? decoded.data : decoded
      } catch (err) {
        console.warn?.('oxide: ox:data odf decode failed', err)
        return
      }
      const route = detail.route
      if (typeof route !== 'string') return
      const loc = (globalThis as { location?: { href: string } }).location
      const winParams = (globalThis as { __oxide?: { params?: unknown } }).__oxide?.params
      input = {
        route,
        url: loc?.href ?? '/',
        params: (winParams as Record<string, string | string[]> | undefined) ?? {},
        data,
      }
    } else {
      return
    }

    try {
      lastInput = input
      adapter.update(input)
    } catch (err) {
      console.warn?.('oxide: ox:data update threw', err)
    }
  }
  doc.addEventListener('ox:data', onData as EventListener)

  const router = createRouter({
    clientBase: opts.clientBase,
    // Track every navigation's input so a component-HMR re-render can
    // replay the CURRENT route's input (not just the boot route's).
    adapter: {
      ...adapter,
      update: (input: Parameters<NonNullable<BootAdapter['update']>>[number]) => {
        lastInput = input
        // §V2-F05: every navigation (goto commit, popstate, prefetch-fed
        // nav) lands here — sync the live connection with the route the
        // page is on now (the envelope's `live` flag rode the input).
        syncLive(input)
        return adapter.update(input)
      },
    },
    onNavigateStart,
    onNavigateEnd,
    ...(opts.manifest ? { manifest: opts.manifest } : {}),
  })
  const disposeRouter = router.attach()
  // V2-F13: the learned prefetcher — only when the server advertised
  // `prefetch:true` in the bootstrap (the typed `prefetch.learned` switch)
  // and a route manifest is present (both the id resolution and the chunk
  // warm-up read it). Everything it does is additive: without the
  // advertisement the loop never starts and the page is byte-identical.
  let disposePrefetch: (() => void) | undefined
  let navCancel: (() => void) | undefined
  const w2 = maybeWindow()
  if (prefetchAdvertised() && opts.manifest && w2) {
    const navigatorConn = (w2.navigator as { connection?: { saveData?: boolean; effectiveType?: string } })
      .connection
    const idle = (w2 as { requestIdleCallback?: (cb: () => void) => unknown }).requestIdleCallback
    const pf = startLearnedPrefetch({
      fetch: (input, init) => w2.fetch(input, init),
      requestIdle: (cb) => {
        if (idle) idle(cb)
        else setTimeout(cb, 1)
      },
      setTimeout: (cb, ms) => setTimeout(cb, ms),
      clearTimeout: (h) => clearTimeout(h as number),
      conn: navigatorConn,
      manifest: opts.manifest,
      currentPath: () => w2.location.pathname,
      loadChunk: (chunk) => {
        const base = opts.clientBase ?? '/client/'
        const url = chunk.startsWith('/') ? chunk : `${base}${chunk}`
        void import(/* @vite-ignore */ url).catch(() => {})
      },
      fetchData: (dataPath) => {
        void w2
          .fetch(`/__data?route=${encodeURIComponent(dataPath)}`, {
            headers: { accept: 'application/oxide+odf, application/json' },
          })
          .catch(() => {})
      },
      injectSpeculationRules: (url) => {
        try {
          const s = doc.createElement('script')
          s.type = 'speculationrules'
          s.textContent = JSON.stringify({
            prefetch: [{ source: 'list', urls: [url], eagerness: 'moderate' }],
          })
          doc.head.append(s)
        } catch {
          // A hostile head is not the prefetcher's problem.
        }
      },
      onCancelOnNavigate: (cancel) => {
        // Cancel in-flight work when a navigation starts (the spec's
        // "cancelled on navigation"). The router hook is a `const`, so the
        // cancel rides the existing onNavigateStart wrapper: `bootWithRouter`
        // passes the same function object into createRouter, and this
        // wrapper decorates the `lastInput`-tracking adapter update that
        // every navigation flows through (`onNavigateStart` fires before
        // the fetch — exactly the cancel point the spec names).
        navCancel = cancel
      },
      debug: (msg) => console.debug?.(`oxide: ${msg}`),
    })
    disposePrefetch = () => pf.dispose()
  }
  return () => {
    disposeRouter()
    disposePrefetch?.()
    disposeLive?.()
    disposeLive = undefined
    liveRoute = undefined
    doc.removeEventListener('ox:data', onData as EventListener)
    bootGlue?.dispose()
    bootGlue = undefined
  }
}

/**
 * Install the boot runtime on `window` without running the island scan.
 * Called by the generated entry before `boot()` so `__oxideRegisterAdapter`
 * is available when the entry imports the framework adapter. No-op outside
 * the browser — safe to call from any module.
 */
export function installBootRuntime(reg?: { adapters?: MixedIslandRegistry['adapters']; islands?: MixedIslandRegistry['islands']; adapter?: FrameworkAdapter; fw?: string }): void {
  const w = maybeWindow()
  if (!w) return
  ensureInstalled(w)
  // §V2-F01: the mixed registry (or the one-adapter shorthand — an
  // `adapter` with its framework key expands to the adapters map).
  if (reg) {
    const state = w.__oxideBoot
    if (!state) return
    let adapters = reg.adapters
    if (!adapters && reg.adapter) {
      const fw = reg.fw ?? '__page__'
      const clientAdapter = reg.adapter
      adapters = { [fw]: async () => ({ clientAdapter }) }
    }
    if (adapters && reg.islands) state.mixed = { adapters, islands: reg.islands }
  }
}

// Install eagerly when the browser context is present, so a hand-written
// entry that imports `boot` and calls `window.__oxideRegisterAdapter`
// directly still works. The SSR/config-loader environment does not reach
// this branch.
{
  const w = maybeWindow()
  if (w) ensureInstalled(w)
}

// §V2-F14: the page answers the service worker's flush fan-out. The
// emitted worker (`crates/bundler/src/pwa.rs`) posts `OXIDE_OUTBOX_FLUSH`
// to every client on activate — a build swap is a flush point for the
// offline action outbox — and this listener replays the queue when it
// arrives. Registered once at module scope: page-lifetime glue like the
// outbox module's own `online` listener (a router teardown does not stop
// the worker from messaging the page), evaluated at most once per
// document. Guarded for the SSR / config-loader environment, and a no-op
// on a page without a service-worker registration to listen on
// (`onSwFlushMessage`'s module-safety contract).
if (typeof window !== 'undefined') onSwFlushMessage()

export {}
