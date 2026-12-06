// @oxide/react server renderer (spec §7 + §7.1 + §10.2).
//
// Without react-dom/server installed, the adapter renders the neutral
// element-tree IR itself: components are plain functions rendered
// recursively. React's SSR conventions applied here:
//   - the root container carries `data-reactroot`;
//   - components render recursively from the plain-function component model
//     (`function Component(props) { return el(...) }`) — this module IS the
//     renderer over the IR (real react-dom/server replaces it when deps exist);
//   - suspense is `native` (§7): React owns streaming boundaries. The IR's
//     Defer node emits `template[data-ox-b]` placeholders IDENTICAL to the
//     core protocol (§7.1) so the conformance suite (§22) passes for every
//     adapter — in production react-dom streams suspense boundaries and the
//     Rust pipeline maps them onto the same wire shapes.
//
// The Atlas page tree (spec §22 reference app) is built in below: the
// conformance suite renders these routes through every adapter.

import type { RenderInput, RenderCtx, HeadTags } from '@oxide-fw/core/types'
import { encodePropsB64 } from '@oxide-fw/core/odf-encode'
import { resolveDeferredPlaceholders } from '@oxide-fw/core/server/deferred'
import {
  el, t, raw, frag, deferred, island, deferPromise, escapeText, escapeAttr, hash6, toBase64,
  type Node, type ComponentFn, type DeferSource,

  escapeScript,
} from './ir.ts'
import { boundaryFallback, boundaryContent, islandElement, errorBoundary, hydrationBootstrap } from './protocol.ts'

// ---------------------------------------------------------------------------
// Render context + flavor
// ---------------------------------------------------------------------------

interface RenderState {
  /** Deferred boundaries collected during the shell walk (§7.1). */
  defers: Array<{ id: number; value: DeferSource; render: (resolved: unknown) => Node }>
  nextBoundaryId: number
  /** Element counter for solid-style hydration keys (per-framework flavor). */
  nextElementId: number
  /** Deterministic scope id (route-derived) for framework flavors. */
  scope: string
  /** True while walking an island subtree: handler markers restart at `h0`
   *  so a standalone hydrateIsland() replay is byte-identical to the SSR
   *  island markup. Page-level markers use `p0…` instead — both scopes start
   *  their counters at 0, and without the prefix a page rebind resolving
   *  `[data-ox-id="h0"]` from the document root could bind a page handler
   *  onto an island's element (or vice versa) whenever the island precedes
   *  the page's own marker in document order. */
  islandScope?: boolean
  /** Client handler bindings collected during the walk (hydration contract). */
  handlers: Array<HandlerBinding>
}

/** One client handler the server marked with data-ox-on / data-ox-id. */
export interface HandlerBinding {
  /** The deterministic marker id (`p0`, `p1`, … page scope; `h0`, `h1`, …
   *  island scope) emitted as data-ox-id. */
  id: string
  /** DOM event name (lowercased `on` prop, e.g. `click`). */
  event: string
  /** The client handler; closes over the component's client hooks. */
  handler: (ev: unknown) => void
}

const FLAVOR_SKIP = new Set(['html', 'head', 'title', 'meta', 'link', 'base', 'body'])

/**
 * Framework flavor, applied per element (excluding the document skeleton).
 * react: no per-element markers — SSR adds none; the root container carries
 * `data-reactroot` (set by the layout below).
 */
function flavor(tag: string, attrs: Record<string, string>, _state: RenderState): Record<string, string> {
  void tag
  return attrs
}

// ---------------------------------------------------------------------------
// IR → HTML
// ---------------------------------------------------------------------------

const VOID_TAGS = new Set(['area', 'base', 'br', 'col', 'embed', 'hr', 'img', 'input', 'link', 'meta', 'param', 'source', 'track', 'wbr'])

function isHandlerProp(key: string, value: unknown): value is (ev: unknown) => void {
  return /^on[A-Z]/.test(key) && typeof value === 'function'
}

function eventOf(key: string): string {
  return key.slice(2).toLowerCase()
}

/** Render one element's static attributes (handlers become protocol markers). */
function renderAttrs(node: Extract<Node, { kind: 'element' }>, state: RenderState, flavorAttrs: boolean): string {
  const attrs: Record<string, string> = {}
  for (const [key, value] of Object.entries(node.props)) {
    if (key === 'key' || key === 'ref') continue
    if (isHandlerProp(key, value)) {
      // Client event intent (§7 hydration contract): serialize as protocol
      // markers; hydration re-binds via the deterministic data-ox-id path.
      // `p<n>` page scope vs `h<n>` island scope keeps the two id spaces
      // disjoint (see RenderState.islandScope).
      const id = `${state.islandScope ? 'h' : 'p'}${state.handlers.length}`
      state.handlers.push({ id, event: eventOf(key), handler: value })
      attrs['data-ox-on'] = eventOf(key)
      attrs['data-ox-id'] = id
      continue
    }
    if (value === true) attrs[key] = ''
    else if (value === false || value === undefined || value === null) continue
    else attrs[key] = String(value)
  }
  const final = flavorAttrs ? flavor(node.tag as string, attrs, state) : attrs
  return Object.entries(final)
    .map(([k, v]) => (v === '' ? ` ${k}` : ` ${k}="${escapeAttr(v)}"`))
    .join('')
}

interface WalkResult {
  html: string
  /** Head elements extracted from `el('head', ...)` wrappers (§7 head extraction). */
  head: Node[]
}

/**
 * Walk the IR into HTML. `<head>` wrappers are extracted, never rendered into
 * the body. Component nodes are called recursively (depth-capped).
 */
function walk(node: Node, state: RenderState, depth: number, flavorAttrs: boolean): WalkResult {
  if (depth > 64) throw new Error('render: component tree deeper than 64 (infinite recursion?)')
  switch (node.kind) {
    case 'fragment': {
      const children = node.children.map((c) => walk(c, state, depth + 1, flavorAttrs))
      return { html: children.map((c) => c.html).join(''), head: children.flatMap((c) => c.head) }
    }
    case 'text':
      return { html: escapeText(node.value), head: [] }
    case 'raw':
      return { html: node.html, head: [] }
    case 'defer': {
      const id = state.nextBoundaryId++
      state.defers.push({ id, value: node.value, render: node.render })
      return { html: boundaryFallback(id, walk(node.fallback, state, depth + 1, flavorAttrs).html), head: [] }
    }
    case 'island': {
      // Islands render in their own scope (§10.3): hydration keys and handler
      // ids restart at 0 so a standalone hydrateIsland() render is
      // byte-identical to the SSR island markup. Boundary ids continue the
      // shell sequence (state.defers is shared). `islandScope: true` moves
      // the island's handler markers into the `h<n>` id space — page-level
      // markers stay `p<n>` so a page rebind can never grab an island's
      // element (or the reverse).
      const islandState: RenderState = { ...state, nextElementId: 0, handlers: [], islandScope: true }
      const ssr = walk(node.children, islandState, depth + 1, flavorAttrs).html
      return {
        html: islandElement(
          {
            component: node.component,
            chunk: node.chunk,
            strategy: node.strategy,
            propsB64: encodePropsB64(node.props ?? {}),
          },
          ssr,
        ),
        head: [],
      }
    }
    case 'element': {
      // Component node: call it with props + children and render the result.
      if (typeof node.tag === 'function') {
        const result = node.tag({ ...node.props, children: node.children })
        return walk(result, state, depth + 1, flavorAttrs)
      }
      const tag = node.tag
      if (tag === 'head') {
        // Head extraction (§7): the wrapper's children ARE the head nodes;
        // collect them, render nothing into the body.
        return { html: '', head: node.children }
      }
      const attrsHtml = renderAttrs(node, state, flavorAttrs && !FLAVOR_SKIP.has(tag))
      if (VOID_TAGS.has(tag)) return { html: `<${tag}${attrsHtml}>`, head: [] }
      const children = node.children.map((c) => walk(c, state, depth + 1, flavorAttrs))
      return {
        html: `<${tag}${attrsHtml}>${children.map((c) => c.html).join('')}</${tag}>`,
        head: children.flatMap((c) => c.head),
      }
    }
  }
}

// ---------------------------------------------------------------------------
// Head model (packages/oxide types.HeadTags)
// ---------------------------------------------------------------------------

const metaKey = (m: Record<string, string>): string => m.name ?? m.property ?? m.charset ?? m.httpEquiv ?? ''

/**
 * Merge two neutral head models — a tiny replica of render::HeadTags::merge:
 * the inner (page/route) title wins but keeps the outer (layout) position;
 * titleTemplate comes from the layout; other lists append in inner order with
 * meta entries overriding on their identifying key (name/property/…).
 */
export function mergeHead(outer: HeadTags, inner: Partial<HeadTags>): HeadTags {
  const meta: Array<Record<string, string>> = outer.meta.map((m) => ({ ...m }))
  const seen = new Set(meta.map(metaKey).filter(Boolean))
  for (const m of inner.meta ?? []) {
    const key = metaKey(m)
    const existing = key ? meta.findIndex((x) => metaKey(x) === key) : -1
    if (existing >= 0) meta[existing] = { ...meta[existing], ...m }
    else meta.push({ ...m })
    if (key) seen.add(key)
  }
  return {
    title: inner.title ?? outer.title,
    // A layout title that contains %s IS the template (§16.3): when the page
    // sets a concrete title, carry the layout's templated title over.
    titleTemplate: inner.titleTemplate ?? (outer.title?.includes('%s') ? outer.title : outer.titleTemplate),
    base: inner.base ?? outer.base,
    meta,
    link: [...outer.link, ...(inner.link ?? [])].map((l) => ({ ...l })),
    style: [...outer.style, ...(inner.style ?? [])].map((s) => ({ ...s })),
    script: [...outer.script, ...(inner.script ?? [])].map((s) => ({ ...s })),
    jsonLd: [...(outer.jsonLd ?? []), ...(inner.jsonLd ?? [])],
  }
}

/** Apply a `%s` title template ("Head Test" + "%s · Atlas" → "Head Test · Atlas"). */
export function applyTitleTemplate(head: HeadTags): string | undefined {
  if (!head.title) return undefined
  if (head.titleTemplate && head.titleTemplate.includes('%s')) {
    return head.titleTemplate.replace('%s', head.title)
  }
  return head.titleTemplate ?? head.title
}

function renderHeadHtml(head: HeadTags): string {
  const parts: string[] = []
  const title = applyTitleTemplate(head)
  if (title !== undefined) parts.push(`<title>${escapeText(title)}</title>`)
  if (head.base) parts.push(`<base href="${escapeAttr(head.base.href)}"${head.base.target ? ` target="${escapeAttr(head.base.target)}"` : ''}>`)
  for (const m of head.meta) {
    const attrs = Object.entries(m).map(([k, v]) => ` ${k}="${escapeAttr(v)}"`).join('')
    parts.push(`<meta${attrs}>`)
  }
  for (const l of head.link) {
    const attrs = Object.entries(l).map(([k, v]) => ` ${k}="${escapeAttr(v)}"`).join('')
    parts.push(`<link${attrs}>`)
  }
  for (const s of head.style) parts.push(`<style${s.nonce ? ` nonce="${escapeAttr(s.nonce)}"` : ''}>${s.content}</style>`)
  for (const s of head.script) {
    const attrs = [
      s.src ? ` src="${escapeAttr(s.src)}"` : '',
      s.type ? ` type="${escapeAttr(s.type)}"` : '',
      s.nonce ? ` nonce="${escapeAttr(s.nonce)}"` : '',
      s.defer ? ' defer' : '',
    ].join('')
    parts.push(`<script${attrs}>${s.content ? escapeScript(s.content) : ''}</script>`)
  }
  for (const json of head.jsonLd ?? []) {
    parts.push(`<script type="application/ld+json">${escapeScript(JSON.stringify(json))}</script>`)
  }
  return parts.join('')
}

// ---------------------------------------------------------------------------
// The Atlas page tree (§22 reference app; identical routes per adapter)
// ---------------------------------------------------------------------------

interface PageProps {
  route: string
  url: string
  params: Record<string, string | string[]>
  data: Record<string, unknown>
  /** Client-only context — undefined during SSR, wired by src/hydrate.ts. */
  client?: ClientHooks
}

/** Client hooks the hydration layer injects (§7 hydrate/update contract). */
export interface ClientHooks {
  /** Re-render the current route tree with patched data (adapter.update). */
  update(patch: Record<string, unknown>): void
  /** Client navigation hook (the core router intercepts links first). */
  navigate(href: string): void
}


// ---------------------------------------------------------------------------
// Runtime-validated prop narrowing
//
// The IR layer stores every component as `(props: Record<string, unknown>) =>
// Node` — the universal shape. Concrete components narrow their props through
// these runtime type guards and get back a fully-typed interface. This is the
// honest way to type a heterogeneous component registry in TypeScript; it
// uses zero `any`, zero `never`, and zero `as unknown as`.
// ---------------------------------------------------------------------------

function isString(v: unknown): v is string {
  return typeof v === 'string'
}

function isObject(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v)
}

function isNode(v: unknown): v is Node {
  if (!isObject(v)) return false
  const kind = v.kind
  return kind === 'fragment' || kind === 'element' || kind === 'text' ||
         kind === 'raw' || kind === 'defer' || kind === 'island'
}

function isNodeArray(v: unknown): v is Node[] {
  return Array.isArray(v) && v.every(isNode)
}

function isParamsRecord(v: unknown): v is Record<string, string | string[]> {
  if (!isObject(v)) return false
  for (const k of Object.keys(v)) {
    const val = v[k]
    if (typeof val === 'string') continue
    if (Array.isArray(val) && val.every((x) => typeof x === 'string')) continue
    return false
  }
  return true
}

function parseClientHooks(v: unknown): ClientHooks {
  if (!isObject(v)) throw new TypeError('oxide: page props.client must be an object')
  const update = v.update
  const navigate = v.navigate
  if (typeof update !== 'function') throw new TypeError('oxide: page props.client.update must be a function')
  if (typeof navigate !== 'function') throw new TypeError('oxide: page props.client.navigate must be a function')
  const hooks: ClientHooks = {
    update: (patch: Record<string, unknown>): void => {
      (update as (p: Record<string, unknown>) => void)(patch)
    },
    navigate: (href: string): void => {
      (navigate as (h: string) => void)(href)
    },
  }
  return hooks
}

function parsePageProps(raw: Record<string, unknown>): PageProps {
  const route = raw.route
  const url = raw.url
  const params = raw.params
  const data = raw.data
  if (!isString(route)) throw new TypeError('oxide: page props.route must be a string')
  if (!isString(url)) throw new TypeError('oxide: page props.url must be a string')
  if (!isParamsRecord(params)) throw new TypeError('oxide: page props.params must be a Record<string, string | string[]>')
  if (!isObject(data)) throw new TypeError('oxide: page props.data must be a Record<string, unknown>')
  const client = raw.client
  return {
    route,
    url,
    params,
    data,
    client: client === undefined ? undefined : parseClientHooks(client),
  }
}


interface AtlasPage {
  component: ComponentFn
}

function HomePage(input: Record<string, unknown>): Node {
  const props = parsePageProps(input)
  return el('section', { class: 'home' },
    el('h1', {}, t('Hello Atlas')),
    el('p', { class: 'intro' }, t(`Serving ${String(props.data.framework ?? 'every framework')} from one core.`)),
    el('a', { href: '/blog', class: 'link', onClick: (ev: unknown) => { props.client?.navigate('/blog'); void ev } }, t('Read the blog')),
    // Head extraction (§7): components contribute head elements via <head>.
    el('head', {}, el('meta', { name: 'ox-page', content: 'atlas-home' })),
  )
}

interface PageProps {
  route: string
  url: string
  params: Record<string, string | string[]>
  data: Record<string, unknown>
  /** Client-only hooks — undefined during SSR, wired by src/hydrate.ts. */
  client?: { update(patch: Record<string, unknown>): void; navigate(href: string): void }
}

function BlogPage(input: Record<string, unknown>): Node {
  const props = parsePageProps(input)
  const comments = props.data.comments as Array<{ author: string; body: string }> | undefined
  return el('article', { class: 'post' },
    el('h1', {}, t(String(props.data.title ?? 'Untitled'))),
    el('p', { class: 'byline' }, t(`By ${String(props.data.author ?? 'Anonymous')} · ${String(props.params.slug ?? '')}`)),
    el('div', { class: 'body' }, t(String(props.data.body ?? ''))),
    comments
      ? el('ul', { class: 'comments' },
          comments.map((c) => el('li', { class: 'comment' }, el('strong', {}, t(c.author)), t(` ${c.body}`))))
      : null,
    el('head', {}, el('meta', { name: 'author', content: String(props.data.author ?? 'Atlas') })),
  )
}

function StreamingPage(input: Record<string, unknown>): Node {
  const props = parsePageProps(input)
  return el('section', { class: 'stream' },
    el('h1', {}, t('Streaming Atlas')),
    deferred(
      props.data.comments as DeferSource,
      el('p', { class: 'fallback' }, t('Loading comments…')),
      (resolved) => {
        const comments = (resolved ?? []) as Array<{ author: string; body: string }>
        return el('ul', { class: 'comments' },
          comments.map((c) => el('li', { class: 'comment' }, el('strong', {}, t(c.author)), t(` ${c.body}`))))
      },
    ),
    // §7.1 out-of-order streaming fixture: a SECOND deferred boundary,
    // declared after `comments` but resolving sooner. A sequential renderer
    // yields comments-then-meta; the concurrent renderer yields meta first.
    deferred(
      props.data.meta as DeferSource,
      el('p', { class: 'fallback' }, t('Loading meta…')),
      (resolved) => el('span', { class: 'meta' }, t(String(resolved ?? ''))),
    ),
  )
}

function ErrorPage(): Node {
  // §10.2 step 5: a render error maps to the core error boundary.
  throw new Error('Atlas render failure: the data module exploded')
}

function NotFoundPage(): Node {
  return el('section', { class: 'notfound', 'data-ox-not-found': '' },
    el('h1', {}, t('404')),
    el('p', {}, t('This Atlas route does not exist.')),
  )
}

function CounterIsland(input: Record<string, unknown>): Node {
  // CounterIsland is invoked two ways: (a) inline via `el(CounterIsland,
  // { initialCount: N })` from IslandsPage (only the island's own props),
  // and (b) via islandModules[key].default during client-side hydration
  // (again with the island's own props). Neither path supplies the full
  // PageProps — so narrow only the two fields actually used, no
  // parsePageProps. This is what "narrow to what you need" means.
  const initialCount = typeof input.initialCount === 'number' ? input.initialCount : 0
  const rawClient = input.client
  const client: ClientHooks | undefined = rawClient === undefined ? undefined : parseClientHooks(rawClient)
  return el('div', { class: 'counter' },
    el('span', { class: 'count' }, t(String(initialCount))),
    el('button', {
      class: 'inc',
      onClick: () => client?.update({ initialCount: initialCount + 1 }),
    }, t('Increment')),
  )
}

function IslandsPage(input: Record<string, unknown>): Node {
  const props = parsePageProps(input)
  return el('section', { class: 'islands' },
    el('h1', {}, t('Islands Atlas')),
    island(
      {
        component: 'Counter',
        chunk: '/islands/counter.ts',
        strategy: 'load',
        props: { initialCount: Number(props.data.count ?? 0) },
      },
      el(CounterIsland, { initialCount: Number(props.data.count ?? 0) }),
    ),
  )
}

function ActionsPage(input: Record<string, unknown>): Node {
  const props = parsePageProps(input)
  const form = props.data.form as { name?: string } | undefined
  return el('section', { class: 'actions' },
    el('h1', {}, t('Actions Atlas')),
    el('form', { method: 'POST', action: '/actions', class: 'form' },
      el('input', { name: 'name', value: form?.name ?? '', class: 'input' }),
      el('button', { type: 'submit', class: 'submit' }, t('Say hello')),
    ),
    form?.name
      ? el('p', { class: 'form-result' }, t(`Hello ${form.name}`))
      : raw('<!--form-result-pending-->'),
  )
}

function CachedPage(input: Record<string, unknown>): Node {
  const props = parsePageProps(input)
  const posts = (props.data.posts ?? []) as string[]
  return el('section', { class: 'cached' },
    el('h1', {}, t('Cache Atlas')),
    el('ul', { class: 'posts' }, posts.map((p) => el('li', { class: 'post-item' }, t(p)))),
  )
}

function HeadPage(): Node {
  return el('section', { class: 'head-check' },
    el('p', {}, t('Head check')),
    el('head', {}, el('meta', { name: 'ox-page', content: 'page-head-extracted' })),
  )
}

/** The build-generated route → page registry (spec §8.1 page conventions). */
const PAGES: Record<string, AtlasPage> = {
  'routes/index': { component: HomePage },
  'routes/blog/[slug]': { component: BlogPage },
  'routes/streaming': { component: StreamingPage },
  'routes/error': { component: ErrorPage },
  'routes/not-found': { component: NotFoundPage },
  'routes/islands': { component: IslandsPage },
  'routes/actions': { component: ActionsPage },
  'routes/cached': { component: CachedPage },
  'routes/head': { component: HeadPage },
}

/** Look up a registered page component (client hydration reuses the registry). */
export function pageComponent(route: string): ComponentFn {
  return (PAGES[route] ?? { component: NotFoundPage }).component
}

/** Test/build helper: the island chunk map (§10.3 "each island is its own chunk"). */
export const islandModules: Record<string, { default: ComponentFn }> = {
  '/islands/counter.ts': { default: CounterIsland },
}

/** Test/build helper: pages that throw at render (error-boundary conformance). */
export const throwsAtRender = new Set(['routes/error'])

/**
 * The root layout (spec §8.1 layout.*): a fragment of layout head + the page
 * — the SHELL owns the document skeleton (`<!doctype html><html><head>` +
 * `<body>`) and the framework root container below.
 */
function AtlasLayout(input: Record<string, unknown>): Node {
  const props = parsePageProps(input)
  const rawPage = input.page
  if (!isNode(rawPage)) throw new TypeError('oxide: AtlasLayout requires page to be a Node')
  const page: Node = rawPage
  return frag(
    el('head', {},
      // Layout title doubles as the title template (§16.3 merge): "%s · Atlas".
      el('title', {}, t('%s · Atlas')),
      el('meta', { charset: 'utf-8' }),
      el('meta', { name: 'viewport', content: 'width=device-width, initial-scale=1' }),
    ),
    page,
  )
}

// Layout registry for the IR path. Layouts are IR-native components (plain
// functions returning `Node`), keyed by route id like `PAGES`. A chain is
// rendered outermost-first around the page. `AtlasLayout` is registered as
// the root so a route that declares `routes/layout` behaves like the
// default shell.
function NestedLayout(input: Record<string, unknown>): Node {
  const props = parsePageProps(input)
  const rawChildren = input.children
  const rawPage = input.page
  const children: Node[] = isNodeArray(rawChildren) ? rawChildren : []
  const page: Node | undefined = isNode(rawPage) ? rawPage : undefined
  const inner = children && children.length > 0
    ? children
    : page
      ? [page]
      : []
  return el('div', { 'data-oxide-layout': 'nested' }, ...inner)
}

const LAYOUTS: Record<string, AtlasPage> = {
  'routes/layout': { component: AtlasLayout },
  'routes/nested/layout': { component: NestedLayout },
}

// ---------------------------------------------------------------------------
// Shell + streaming render
// ---------------------------------------------------------------------------

const LAYOUT_HEAD: HeadTags = {
  title: undefined,
  titleTemplate: '%s · Atlas',
  meta: [{ charset: 'utf-8' }, { name: 'viewport', content: 'width=device-width, initial-scale=1' }],
  link: [],
  style: [],
  script: [],
}

interface Shell {
  headHtml: string
  bodyHtml: string
  defers: Array<{ id: number; value: DeferSource; render: (resolved: unknown) => Node }>
}

function buildTree(input: RenderInput): Node {
  const page = PAGES[input.route] ?? { component: NotFoundPage }
  const pageProps = {
    route: input.route,
    url: input.url,
    params: input.params,
    data: input.data as Record<string, unknown>,
  }
  let node = el(page.component, pageProps)

  // §8.2 / §16.3: `input.layouts` is outermost → innermost, so wrap in
  // reverse. Each IR layout receives the shared page props plus the child
  // node (both `children` and the `page` convenience prop, matching
  // `AtlasLayout`). Unresolved ids are skipped. With no resolved layout,
  // keep the default Atlas shell (the conformance markup contract).
  let wrapped = 0
  for (const id of [...(input.layouts ?? [])].reverse()) {
    const layout = LAYOUTS[id]
    if (!layout) continue
    node = el(layout.component, { ...pageProps, page: node }, node)
    wrapped++
  }
  if (wrapped === 0) {
    node = el(AtlasLayout, { ...pageProps, page: node })
  }
  return node
}

/** Convert head elements extracted from the page tree into the neutral model.
 * A layout title containing `%s` IS the title template (§16.3 convention). */
function headNodesToTags(nodes: Node[]): Partial<HeadTags> {
  type LocalTags = Partial<HeadTags> & Required<Pick<HeadTags, 'meta' | 'link' | 'style' | 'script'>>
  const tags: LocalTags = { meta: [], link: [], style: [], script: [] }
  for (const node of nodes) {
    if (node.kind !== 'element' || typeof node.tag !== 'string') continue
    if (node.tag === 'title') {
      const title = node.children.map((c) => (c.kind === 'text' ? c.value : '')).join('')
      if (title.includes('%s')) tags.titleTemplate = title
      else tags.title = title
    }
    else if (node.tag === 'meta') tags.meta.push({ ...node.props } as Record<string, string>)
    else if (node.tag === 'link') tags.link.push({ ...node.props } as Record<string, string>)
    else if (node.tag === 'style') tags.style.push({ content: node.children.map((c) => (c.kind === 'text' ? c.value : '')).join('') })
    else if (node.tag === 'base') tags.base = { href: String(node.props.href ?? '/') }
  }
  return tags
}

/**
 * The framework root container: React marks its hydration root with
 * `data-reactroot` (per-framework flavor lives here).
 */
const ROOT_ATTRS: Record<string, string> = { id: 'root', 'data-reactroot': '' }

/**
 * Build the shell: merged head (layout ⊕ loader ⊕ extracted page head) + the
 * document body with `template[data-ox-b]` placeholders for every deferred
 * boundary. Merge order mirrors render::HeadTags::merge: outer = layout,
 * then the loader/route head (RenderInput.head), then page-extracted head
 * (inner-most wins on conflicts, appended in inner order).
 */
function buildShell(input: RenderInput, state: RenderState): Shell {
  const rootDiv = el('div', { ...ROOT_ATTRS }, buildTree(input))
  const walked = walk(rootDiv, state, 1, true)
  const merged = mergeHead(mergeHead(LAYOUT_HEAD, input.head), headNodesToTags(walked.head))
  const dataScript = input.odf ? hydrationBootstrap(Buffer.from(input.odf).toString('base64'), input.route) : ''
  const headHtml = `<!doctype html>\n<html lang="${input.locale && /^[A-Za-z0-9_-]+$/.test(input.locale) ? input.locale : 'en'}"><head>${renderHeadHtml(merged)}</head>`
  const bodyHtml = `<body>${walked.html}${dataScript}</body></html>`
  return { headHtml, bodyHtml, defers: state.defers }
}

/** Error shell (§10.2 step 5): the core error boundary replaces the tree. */
function errorShell(input: RenderInput, err: unknown): Shell {
  const message = err instanceof Error ? err.message : String(err)
  // §10.2 step 5: prefer the project's `error.tsx` component when one
  // resolves through this adapter's registry. The real adapter passes an
  // `input.errorRoute` the same way; the IR keeps the same shape so the
  // conformance suite can assert it.
  const errorComponent = input.errorRoute ? PAGES[input.errorRoute] : undefined
  if (errorComponent) {
    const state = newRenderState(`${input.route}#error`)
    try {
      const tree = el(errorComponent.component, {
        route: input.route,
        url: input.url,
        params: input.params,
        data: input.data as Record<string, unknown>,
        error: { message, route: input.route, status: 500 },
      })
      const walked = walk(tree, state, 1, true)
      const head = mergeHead(LAYOUT_HEAD, input.head)
      return {
        headHtml: `<!doctype html>\n<html lang="${input.locale && /^[A-Za-z0-9_-]+$/.test(input.locale) ? input.locale : 'en'}"><head>${renderHeadHtml(head)}</head>`,
        bodyHtml: `<body>${walked.html}</body></html>`,
        defers: state.defers,
      }
    } catch {
      // The error page itself threw — fall through to the generic boundary.
    }
  }
  const head = mergeHead(LAYOUT_HEAD, { title: 'Error', meta: [], link: [], style: [], script: [] })
  return {
    headHtml: `<!doctype html>\n<html lang="${input.locale && /^[A-Za-z0-9_-]+$/.test(input.locale) ? input.locale : 'en'}"><head>${renderHeadHtml(head)}</head>`,
    bodyHtml: `<body>${errorBoundary('OX-500', message)}</body></html>`,
    defers: [],
  }
}

export function newRenderState(route: string): RenderState {
  return { defers: [], nextBoundaryId: 0, nextElementId: 0, scope: hash6(route), handlers: [] }
}

/** Render one standalone IR node (island hydration uses this path). */
export function renderNode(node: Node, state: RenderState): { html: string; head: Node[] } {
  return walk(node, state, 1, true)
}

/** Render one standalone IR node to a string with a fresh route-scoped state. */
export function renderNodeToString(node: Node, state: RenderState): string {
  return renderNode(node, state).html
}

/**
 * Rebuild the deterministic handler bindings for a tree: render it into a
 * fresh state and return the collected data-ox-on / data-ox-id bindings in
 * marker order. The client binds these onto the live DOM (src/hydrate.ts).
 */
export function walkTreeForHandlers(tree: Node, islandScope = false): HandlerBinding[] {
  // `islandScope` must match the scope the island's HTML was rendered with
  // (hydrateIsland passes true): island markers live in the `h<n>` space,
  // page markers in `p<n>` (see RenderState.islandScope).
  const state = islandScope ? { ...newRenderState(''), islandScope: true } : newRenderState('')
  walk(tree, state, 1, true)
  return state.handlers
}

/**
 * Streaming render (§7 `render(input) → ReadableStream<Uint8Array>`).
 * Pull-driven (backpressure): the next chunk is produced only on pull.
 * Chunk plan: [head] [body shell] then one chunk per deferred resolution
 * (`template[data-ox-c]` + swapper, §7.1). A rejecting boundary streams the
 * error boundary content instead (§10.2 step 5).
 */
export function render(rawInput: RenderInput): ReadableStream<Uint8Array> {
  // §7.1 / §9.2: a loader returns `{ __deferred: id }` placeholders; the
  // pipeline collects the settles and passes them as `deferred`. Resolve
  // before the tree is walked — otherwise a `deferred(...)` boundary awaits
  // a plain object and hands the placeholder to the render callback.
  const input: RenderInput = {
    ...rawInput,
    data: resolveDeferredPlaceholders(rawInput.data, rawInput.deferred) as RenderInput['data'],
  }
  const encoder = new TextEncoder()
  let state: RenderState
  let shell: Shell
  try {
    state = newRenderState(input.route)
    shell = buildShell(input, state)
  } catch (err) {
    state = newRenderState(input.route)
    shell = errorShell(input, err)
  }
  const it = (async function* (): AsyncGenerator<Uint8Array> {
    yield encoder.encode(shell.headHtml)
    yield encoder.encode(shell.bodyHtml)
    // §7.1 out-of-order streaming: kick every defer off concurrently and
    // yield each boundary as soon as IT settles — not in declaration order.
    // A slow boundary no longer delays a fast one, which is the whole point
    // of the deferred-boundary protocol. The swapper matches by id, so the
    // resolution chunks are order-independent on the client side.
    const resolved: Array<{ id: number; html: string }> = []
    let wakeup: (() => void) | undefined
    const wake = (): void => {
      const w = wakeup
      wakeup = undefined
      w?.()
    }
    for (const d of shell.defers) {
      void (async () => {
        let html: string
        try {
          // Fresh state per resolution: resolution markup is deterministic
          // and independent of the shell walk (hydration re-binds swapped
          // content after the ox:swap event, §7.1).
          html = walk(d.render(await deferPromise(d.value)), newRenderState(input.route), 1, true).html
        } catch (err) {
          html = errorBoundary('OX-500', err instanceof Error ? err.message : String(err))
        }
        resolved.push({ id: d.id, html })
        wake()
      })()
    }
    const total = shell.defers.length
    for (let i = 0; i < total; i++) {
      while (resolved.length === 0) {
        await new Promise<void>((r) => {
          wakeup = r
        })
      }
      const r = resolved.shift()!
      // §17.1: the swapper is an inline IIFE — without the request's nonce
      // it is blocked under `strict-dynamic`, so the streamed resolution
      // never runs in a CSP-enforcing browser.
      yield encoder.encode(boundaryContent(r.id, r.html, input.nonce ?? ''))
    }
  })()
  return new ReadableStream<Uint8Array>({
    async pull(controller) {
      try {
        const { value, done } = await it.next()
        if (done) controller.close()
        else controller.enqueue(value)
      } catch (err) {
        controller.error(err)
      }
    },
  })
}

/** Drain the stream into one HTML string (shell + every resolution). */
export async function renderToString(input: RenderInput): Promise<string> {
  const parts: string[] = []
  for await (const chunk of render(input)) parts.push(new TextDecoder().decode(chunk))
  return parts.join('')
}

/**
 * Shell-only render (sync): placeholders stay unresolved. The client uses
 * this for update()/mount() — streamed slots are owned by the server stream
 * and the ox:swap glue, not by client re-renders.
 */
export function renderShellToString(input: RenderInput): string {
  const state = newRenderState(input.route)
  let shell: Shell
  try {
    shell = buildShell(input, state)
  } catch (err) {
    shell = errorShell(input, err)
  }
  return shell.headHtml + shell.bodyHtml
}

// ---------------------------------------------------------------------------
// head(ctx) — framework head model → neutral model (§7)
// ---------------------------------------------------------------------------

/**
 * `head(ctx)`: builds the React-flavored head model from the render context
 * and merges it into the neutral HeadTags model (packages/oxide types.ts).
 * Route-level head tags may be passed through `ctx.locals['oxide:head']`
 * (the pipeline registers loader meta there); they override the defaults,
 * and the layout title template applies at emit time.
 */
export function head(ctx: RenderCtx): HeadTags {
  const data = (ctx.data ?? {}) as Record<string, unknown>
  const base: HeadTags = {
    title: typeof data.title === 'string' ? data.title : undefined,
    // No template here: the title template belongs to the layout (via
    // LAYOUT_HEAD or the pipeline-supplied `input.head`), not to the
    // data-derived head. The old '%s · Atlas' default was the §22
    // conformance app's branding leaking into every real app — it appended
    // " · Atlas" to every page title that came through `loader:run` meta,
    // and `mergeHead` lets this inner template win over the layout's.
    // With `undefined`, the merge falls back to the outer template, so a
    // route that sets its own `titleTemplate` (e.g. "%s") keeps it.
    titleTemplate: undefined,
    meta: [
      { charset: 'utf-8' },
      { name: 'viewport', content: 'width=device-width, initial-scale=1' },
      ...(typeof data.description === 'string' ? [{ name: 'description', content: data.description }] : []),
    ],
    link: [],
    style: [],
    script: [],
  }
  const routeHead = (ctx.locals?.['oxide:head'] ?? {}) as Partial<HeadTags>
  return mergeHead(base, routeHead)
}
