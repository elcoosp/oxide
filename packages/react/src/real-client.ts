// @oxide/react real client page root (spec §8.4 + §10.3).
//
// The manifest-driven `update()` / `hydrate()` / `mount()` path in
// ./hydrate.ts needs React's own client runtime to render (or hydrate) the
// REAL page component a route's client chunk exports — the same job
// `react-dom/client` does for islands in ./hydrate-island-real.ts, but for
// the whole page root. This module loads `react` + `react-dom/client`
// lazily and cached (the exact convention of ./real-ssr.ts on the server
// side): when the optional peer deps are absent the page path stays on the
// IR fallback and nothing here throws.
//
// All shapes are structural — the real modules satisfy them, and tests can
// hand-lookalikes via the same dynamic-import seam the server module uses.

export interface ReactClientLike {
  createElement(type: unknown, props: Record<string, unknown> | null): unknown
  /**
   * §10.3 hydration gate: the passive-effect hook of the loaded `react`
   * module. `mountReactPageRoot` reads it to wrap the tree in a
   * `makeHydrationGate` component whose effect fires only after the
   * hydration commit — the signal `whenHydrated` waits on. Optional: a
   * React build without hooks (never in practice) falls back to calling
   * `onHydrated` right after `hydrateRoot`, i.e. the pre-gate behavior.
   */
  useEffect?(effect: () => void | (() => void), deps?: readonly unknown[]): void
  version?: string
}

export interface ReactRootLike {
  render(node: unknown): void
  unmount(): void
}

export interface ReactDomClientLike {
  createRoot(container: Element): ReactRootLike
  hydrateRoot(
    container: Element,
    node: unknown,
    options?: { onRecoverableError?: (e: unknown) => void },
  ): ReactRootLike
  version?: string
}

/** Uniform handle the page path drives regardless of framework. */
export interface RealPageRoot {
  /** Re-render with a NEW component + props (navigation swap). A navigation
   *  to a different route needs a different Component; the closure from
   *  `mountReactPageRoot` captured the ORIGINAL one, so the previous
   *  `update(props)` signature re-rendered the old component with new
   *  props — a client nav never changed the page. */
  update(Component: unknown, props: Record<string, unknown>): void
  /** Unmount the tree (route teardown / client-root dispose). */
  dispose(): void
}

let cached: { react: ReactClientLike; client: ReactDomClientLike } | undefined
let attempted = false

async function load(): Promise<{ react: ReactClientLike; client: ReactDomClientLike } | undefined> {
  if (cached) return cached
  if (attempted) return undefined
  attempted = true
  try {
    // Dynamic so both are code-split into a runtime chunk the browser only
    // fetches when a manifest-driven page render actually happens (§6.4).
    const [reactMod, clientMod] = await Promise.all([
      import('react') as Promise<{ default?: ReactClientLike } & ReactClientLike>,
      import('react-dom/client') as Promise<{ default?: ReactDomClientLike } & ReactDomClientLike>,
    ])
    const react = (reactMod.default ?? reactMod) as ReactClientLike
    const client = (clientMod.default ?? clientMod) as ReactDomClientLike
    if (typeof react.createElement !== 'function') return undefined
    if (typeof client.createRoot !== 'function' && typeof client.hydrateRoot !== 'function') {
      return undefined
    }
    cached = { react, client }
    return cached
  } catch {
    // Optional peers not installed → the IR fallback owns the page.
    return undefined
  } finally {
    // §3.10 parity with hydrate-island-real.ts: a single transient failure
    // (dev-server restart, HMR outage) must not pin the page path to the IR
    // fallback for the rest of the session — the island path deliberately
    // retries. When the deps are genuinely absent the retry still fails
    // fast (the loader caches the failed specifier), so the steady state
    // costs nothing.
    if (!cached) attempted = false
  }
}

/** True when `react` + `react-dom/client` are resolvable at runtime. */
export async function isReactClientAvailable(): Promise<boolean> {
  return (await load()) !== undefined
}

/**
 * Mount (or hydrate) a REAL page component into the page container with
 * React's own client runtime.
 *
 * - `hydrate: true` → `hydrateRoot` attaches to the server-rendered markup
 *   in `container` (§10.3 hydration). On IR-replayed markup React reports a
 *   recoverable mismatch and client-renders the real tree — the correct
 *   end state either way.
 * - `hydrate: false` → `createRoot` + `render` for an empty container
 *   (SPA mount, or a post-navigation fresh paint).
 *
 * Returns `undefined` when React is not installed — callers fall back to
 * the IR renderer. The returned {@link RealPageRoot} re-renders on
 * navigation via `root.render` (a React root updates in place) and unmounts
 * on dispose.
 */
/**
 * §8.2 / §16.3: wrap a page component in its layout chain.
 *
 * The swap logic shared by the initial mount, hydration, and navigation
 * update. The outermost layout is applied last (loops from
 * `layouts.length - 1` down to 0), so `layouts[0]` ends up outermost —
 * the exact tree the SSR adapter emits.
 *
 * Exported for L6(b): the swap logic is what the Playwright navigation
 * spec asserts at the DOM level, but the tree assembly is worth pinning
 * at the unit level — a layout order regression would render
 * Inner(Outer(Page)) which is valid React but wrong markup, and no
 * Playwright assertion today covers that.
 */
export function nestLayouts(
  react: { createElement: (C: unknown, p: Record<string, unknown>) => unknown },
  Component: unknown,
  props: Record<string, unknown>,
  layouts: Array<{ id: string; Component: unknown }>,
): unknown {
  let node: unknown = react.createElement(Component, props)
  for (let i = layouts.length - 1; i >= 0; i--) {
    const layout = layouts[i]
    if (layout === undefined) continue
    node = react.createElement(layout.Component, { children: node })
  }
  return node
}

/**
 * §10.3 hydration gate — the commit signal island mounts wait on.
 *
 * `makeHydrationGate` builds a component that renders ONLY its children
 * (no DOM of its own, so the server tree and the client tree stay
 * byte-identical) and calls `onCommitted` from a passive effect. React
 * runs passive effects only after the render commits — so when the effect
 * fires, the hydration has claimed the SSR markup and a separate island
 * root may safely insert DOM inside `<ox-island>` hosts. That is the
 * invariant the boot's island scan needs: before this gate, the scan
 * started on a microtask after `adapter.hydrate()` returned, but the
 * real-React path defers the `hydrateRoot` call itself behind async chunk
 * loads (`componentFor` + `load()` in hydrate.ts) — on a warm module cache
 * the island's `createRoot(host).render()` committed first, React's
 * hydration then found island content inside the empty SSR host and threw
 * "Hydration failed because the server rendered HTML didn't match the
 * client". No microtask/timeout ordering can fix that; only a commit
 * signal from React itself can.
 *
 * Returns `undefined` when the loaded React has no `useEffect` — the
 * caller then falls back to calling `onCommitted` right after the root
 * call (the pre-gate behavior, documented at `ReactClientLike.useEffect`).
 *
 * The gate is built ONCE per root and reused by `update()` re-renders: a
 * new Gate identity per render would unmount/remount the whole tree on
 * the first navigation.
 *
 * Exported for tests: the gate's mechanics (effect registered, children
 * passed through, callback fired by the effect) are pinned at the unit
 * level with a hand-made React lookalike — the real `hydrateRoot` needs
 * a live DOM no node test has.
 */
export interface HydrationGate {
  /** The gate component — render it with the page tree as children. */
  Gate: (props: { children: unknown }) => unknown
  /** Wrap `tree` in the gate. */
  wrap(tree: unknown): unknown
}

export function makeHydrationGate(
  react: ReactClientLike,
  onCommitted: () => void,
): HydrationGate | undefined {
  const useEffect = react.useEffect
  if (typeof useEffect !== 'function') return undefined
  const Gate = (props: { children: unknown }): unknown => {
    useEffect(() => {
      onCommitted()
    }, [])
    return props.children
  }
  return {
    Gate,
    wrap: (tree: unknown): unknown => react.createElement(Gate, { children: tree }),
  }
}

export async function mountReactPageRoot(
  container: Element,
  Component: unknown,
  props: Record<string, unknown>,
  opts: {
    hydrate?: boolean
    // §8.2: layout components to nest, OUTERMOST first. Empty ⇒ page only.
    layouts?: Array<{ id: string; Component: unknown }>
    /**
     * §10.3: called exactly once, from the hydration gate's passive
     * effect — i.e. after the page root's render has COMMITTED. The boot
     * awaits this (via the adapter's `whenHydrated`) before scanning
     * islands, so no island mount can land inside `<ox-island>` while
     * React is still hydrating the host. Without `useEffect` on the
     * loaded React the callback fires right after the root call instead
     * (degraded, pre-gate behavior). Omitted ⇒ no gate, no callback.
     */
    onHydrated?: () => void
  } = {},
): Promise<RealPageRoot | undefined> {
  const rt = await load()
  if (!rt) return undefined
  const layouts = opts.layouts ?? []
  // Build `<Outer><Inner>…<Page props/></Inner></Outer>` — outermost first
  // by wrapping the page then each layout from the inside out. The SSR
  // adapter produces this exact tree; a bare page here throws React #418
  // on the layout markup.

  // §10.3: one gate per root, built once and reused by `update()`.
  const gate = opts.onHydrated ? makeHydrationGate(rt.react, opts.onHydrated) : undefined
  const wrap = (node: unknown): unknown => (gate ? gate.wrap(node) : node)

  let root: ReactRootLike
  if (opts.hydrate) {
    root = rt.client.hydrateRoot(container, wrap(nestLayouts(rt.react, Component, props, layouts)))
  } else {
    root = rt.client.createRoot(container)
    root.render(wrap(nestLayouts(rt.react, Component, props, layouts)))
  }
  // No hooks on the loaded React: the gate could not be built, so the
  // commit signal degrades to "root call returned" — the pre-gate
  // behavior. (With hooks this branch never runs: the gate's effect is
  // the only caller.)
  if (opts.onHydrated && !gate) opts.onHydrated()
  return {
    update(C: unknown, next: Record<string, unknown>): void {
      root.render(wrap(nestLayouts(rt.react, C, next, layouts)))
    },
    dispose(): void {
      try {
        root.unmount()
      } catch {
        // unmount throws if the container was already detached; best effort.
      }
    },
  }
}
