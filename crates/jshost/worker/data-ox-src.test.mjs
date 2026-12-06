// Tests for the SSR `data-ox-src` stamp (`./data-ox-src.mjs`) — the JS
// twin of `crates/compiler/src/data_src.rs`. Mirrors the Rust cases
// (`module_pin_route_module_stamps_once`, `probe_fragment_walk`, …) so
// the two pipelines stay byte-identical: same components recognized,
// same first element, same `path:line` value.
//
// Run: `node --test data-ox-src.test.mjs` (from this directory).
import test from 'node:test'
import assert from 'node:assert/strict'
import { injectDataOxSrc } from './data-ox-src.mjs'

const stamp = (code, lang, path) => injectDataOxSrc(code, lang, path)

test('route module: anonymous default export stamps its first element once', () => {
  const out = stamp('export default function () {\n  return <main>hi</main>;\n}\n', 'tsx', 'src/routes/page.tsx')
  assert.equal(out, 'export default function () {\n  return <main data-ox-src="src/routes/page.tsx:1">hi</main>;\n}\n')
})

test('fragment walk: the first element INSIDE the fragment is stamped, not the fragment', () => {
  const src = 'function Page() {\n  return (\n    <>\n      <section id="a" />\n      <p>after</p>\n    </>\n  );\n}\n'
  const out = stamp(src, 'tsx', 'src/a.tsx')
  // The stamp inserts ` data-ox-src="…"` before the `/` of a self-closing
  // tag (the Rust half's rule): the source's own space before `/>` plus
  // the inserted space, and the slash stays attached to the bracket.
  assert.ok(out.includes('<section id="a"  data-ox-src="src/a.tsx:1"/>'))
  assert.ok(!out.includes('<> data-ox-src'))
  assert.ok(!out.includes('<p data-ox-src'))
})

test('line is the declaration line, per component', () => {
  const src = 'export function Root() {\n  return <div>1</div>;\n}\n\nexport function Nav() {\n  return <nav>2</nav>;\n}\n'
  const out = stamp(src, 'tsx', 'src/routes/layout.tsx')
  assert.ok(out.includes('<div data-ox-src="src/routes/layout.tsx:1">'))
  // Nav is DECLARED on line 5 (`export function Nav() {`); the line is
  // the declaration's, not the returned element's (line 6).
  assert.ok(out.includes('<nav data-ox-src="src/routes/layout.tsx:5">'))
})

test('lowercase helpers are not components; arrow implicit return stamps', () => {
  const src = 'function helper() { return <p>h</p>; }\nexport const Card = () => <article>c</article>;\n'
  const out = stamp(src, 'tsx', 'src/m.tsx')
  assert.ok(!out.includes('<p data-ox-src'))
  assert.ok(out.includes('<article data-ox-src="src/m.tsx:2">'))
})

test('class component: first JSX-bearing method wins', () => {
  const src = 'class Widget extends React.Component {\n  render() {\n    return <div>w</div>;\n  }\n}\n'
  const out = stamp(src, 'tsx', 'src/w.tsx')
  assert.ok(out.includes('<div data-ox-src="src/w.tsx:1">'))
})

test('ternary return stamps the consequent only', () => {
  const src = 'export default function P({ c }) { return c ? <main>x</main> : <section>y</section>; }\n'
  const out = stamp(src, 'tsx', 'src/p.tsx')
  assert.ok(out.includes('<main data-ox-src="src/p.tsx:1">'))
  assert.ok(!out.includes('<section data-ox-src'))
})

test('unparseable source is returned untouched (null)', () => {
  assert.equal(stamp('function broken( { return <div></div> }', 'tsx', 'src/b.tsx'), null)
})

test('a language neither pass owns returns null', () => {
  assert.equal(stamp('export const x = 1', 'ts', 'src/a.ts'), null)
})

test('jsx files do not parse TypeScript casts (mirrors the Rust source type)', () => {
  assert.equal(stamp('export function A() { return <div>{x as string}</div>; }', 'jsx', 'src/a.jsx'), null)
})

test('idempotent: an already-stamped element is left alone', () => {
  const src = 'export default function Page() { return <main data-ox-src="src/routes/page.tsx:1">hi</main>; }\n'
  assert.equal(stamp(src, 'tsx', 'src/routes/page.tsx'), null)
})

test('vue template: first element of <template> stamped with path:1', () => {
  const out = stamp('<template><p>hi</p></template>', 'vue', 'src/routes/index/page.vue')
  assert.equal(out, '<template><p data-ox-src="src/routes/index/page.vue:1">hi</p></template>')
})

test('svelte markup: first element after </script> stamped with path:1', () => {
  const out = stamp('<script>let x = 1;</script><h1>hi</h1>', 'svelte', 'src/a.svelte')
  assert.equal(out, '<script>let x = 1;</script><h1 data-ox-src="src/a.svelte:1">hi</h1>')
})

test('self-closing first element keeps the slash attached', () => {
  const out = stamp('export function A() { return <input type="text" />; }', 'tsx', 'src/a.tsx')
  assert.ok(out.includes('<input type="text"  data-ox-src="src/a.tsx:1"/>'))
})
