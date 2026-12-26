// V2-E02 tail — the Svelte adapter's typed navigation re-exports (the
// §V2-E02 acceptance's Svelte package entry). The SFC `<Link>` component
// rides `src/Link.svelte`; the plain TS module (`src/link.ts`) carries the
// typed navigation entries app code imports, and is what tsc checks here.
import { href, goto, parseSearch } from '@oxide-fw/svelte'

const url: string = href('/blog/oxide', { slug: 'oxide' })
const blog = new URLSearchParams('tag=rust')

export { url, blog, goto, parseSearch }
