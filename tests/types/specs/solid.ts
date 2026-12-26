// V2-E02 tail — the Solid adapter's typed navigation twin (the §V2-E02
// acceptance's Solid package entry). `Link` compiles with the correct
// usage; the reject-pins ride the generated overloads in `specs/core.ts`.
import { Link, href, goto, parseSearch } from '@oxide-fw/solid'

// Correct usage compiles.
Link({
  route: '/blog/oxide',
  params: { slug: 'oxide' },
  opts: { hash: 'top' },
  children: 'Read the post',
})

const url: string = href('/blog/oxide', { slug: 'oxide' })

export { url, goto, parseSearch }
