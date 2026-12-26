// V2-E02 tail — the Vue adapter's typed navigation twin (the §V2-E02
// acceptance's Vue package entry). `Link` compiles with the correct usage;
// the reject-pins ride the generated overloads in `specs/core.ts`.
import { Link, href, goto, parseSearch } from '@oxide-fw/vue'

// Correct usage compiles (the props object is the component's shape; the
// children come from the default slot or the `children` prop).
Link({
  route: '/blog/oxide',
  params: { slug: 'oxide' },
  opts: { hash: 'top' },
  children: 'Read the post',
})

const url: string = href('/blog/oxide', { slug: 'oxide' })

export { url, goto, parseSearch }
