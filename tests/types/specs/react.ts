// V2-E02 tail — the React adapter's typed navigation surface participates
// in the type fixture (§V2-E02 acceptance: "in all four adapter
// packages"). The `Link` component compiles with the correct usage; the
// reject-pins ride the generated overloads (the Link's `hrefFor` runtime
// is deliberately loose — the generated declarations are the type check,
// per the adapter twin's recorded contract).
import { Link, href, goto, parseSearch } from '@oxide-fw/react'

// Correct usage compiles.
Link({
  route: '/blog/oxide',
  params: { slug: 'oxide' },
  opts: { hash: 'top' },
  children: 'Read the post',
})
Link({ route: '/', children: 'Home' })

// The adapter's navigation re-exports are the core client's runtime.
const url: string = href('/blog/oxide', { slug: 'oxide' })
const aSearch = new URLSearchParams('page=2')

export { url, aSearch, goto, parseSearch }
