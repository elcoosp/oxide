// V2-E02 tail — the generated `href` overloads are the TYPE check
// (`docs/spec-v0.2-draft.md` §V2-E02: "wrong params, missing params and
// wrong search types are rejected"). The `href` import binds to the
// GENERATED declarations (`app/.oxide/types/routes.d.ts`, written by the
// real typegen from this fixture app's routes); `Search` rides the
// generated `declare module "oxide"` augmentation.
import { href } from '../app/.oxide/types/routes'
import type { Search } from 'oxide'

// --- the search-less overload forms still resolve first (the additive
// --- overload contract: existing call sites keep compiling)
href('/')
href('/blog/oxide', { slug: 'oxide' })

// --- the typed search options compile on declaring routes
href('/', { search: { page: 2 } })
href('/', { search: { page: 2 }, hash: 'top' })
href('/blog/oxide', { slug: 'oxide' }, { search: { tag: 'rust' } })

// --- wrong params are rejected
// @ts-expect-error - wrong param name on a typed route
href('/blog/oxide', { wrong: 'x' })

// @ts-expect-error - missing params on a typed route
href('/blog/oxide')

// @ts-expect-error - params where the route has none
href('/', { oops: 1 })

// @ts-expect-error - wrong param value type
href('/blog/oxide', { slug: 42 })

// --- wrong search types are rejected
// @ts-expect-error - wrong search value type (page is an integer)
href('/', { search: { page: 'two' } })

// @ts-expect-error - unknown search key (excess property check)
href('/', { search: { nope: 1 } })

// @ts-expect-error - wrong search value type on the blog route (tag is a string)
href('/blog/oxide', { slug: 'x' }, { search: { tag: 42 } })

// --- the `Search<R>` module augmentation is typed
const homeSearch: Search<'/'> = { page: 1 }
// @ts-expect-error - the search accessor rejects a wrong dimension type
const badSearch: Search<'/'> = { page: 'x' }
export { homeSearch, badSearch }
