// makeHydrationGate (§10.3) — the commit signal island mounts wait on.
//
// The gate wraps the page tree in a component that renders ONLY its
// children (no DOM of its own) and calls `onCommitted` from a passive
// effect. React runs passive effects only after the render commits, so
// the effect firing IS the hydration-commit signal — the boot's island
// scan must not start before it. These tests pin the gate's mechanics
// with a hand-made React lookalike (the real `hydrateRoot` needs a live
// DOM no node test has).
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { makeHydrationGate, type ReactClientLike } from '../src/real-client.ts'

function fakeReact(): { react: ReactClientLike; effects: Array<() => void | (() => void)> } {
  const effects: Array<() => void | (() => void)> = []
  const react: ReactClientLike = {
    createElement(type: unknown, props: Record<string, unknown> | null): unknown {
      return { type, props }
    },
    useEffect(effect: () => void | (() => void)): void {
      effects.push(effect)
    },
  }
  return { react, effects }
}

test('hydration gate: wraps the tree, registers one effect, passes children through', () => {
  const { react, effects } = fakeReact()
  const tree = { page: 'LandingPage' }
  let committed = 0
  const gate = makeHydrationGate(react, () => {
    committed++
  })
  assert.ok(gate, 'a gate is built when useEffect exists')
  const wrapped = gate.wrap(tree)
  const el = wrapped as { type: unknown; props: { children: unknown } }
  assert.equal(el.type, gate.Gate, 'the wrapper element is the gate component')
  assert.equal(el.props.children, tree, 'the page tree rides as children')
  // The effect is registered when the gate RENDERS, not when it is built.
  assert.equal(effects.length, 0, 'no effect before the gate renders')
  assert.equal(committed, 0, 'no commit signal before the effect runs')
  const rendered = gate.Gate({ children: tree })
  assert.equal(rendered, tree, 'the gate renders only its children (no DOM of its own)')
  assert.equal(effects.length, 1, 'exactly one passive effect registered')
  const effect = effects[0]
  if (effect === undefined) throw new Error('effect missing')
  effect()
  assert.equal(committed, 1, 'the effect fires the commit callback')
  effect()
  assert.equal(committed, 2, 'the callback fires once per effect run (React runs it once)')
})

test('hydration gate: no useEffect on the loaded React means no gate', () => {
  const react: ReactClientLike = {
    createElement(type: unknown, props: Record<string, unknown> | null): unknown {
      return { type, props }
    },
  }
  const gate = makeHydrationGate(react, () => {})
  assert.equal(gate, undefined, 'the caller falls back to the pre-gate behavior')
})
