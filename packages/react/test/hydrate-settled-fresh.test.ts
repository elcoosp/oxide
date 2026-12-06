// whenPageHydrated with no root (§10.3) — kept in its own file so this
// process never creates a root: adapters that never hydrate one (plain
// `boot()` pages) must not hang the island scan — with no tracker the
// signal is already resolved.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { whenPageHydrated } from '../src/hydrate.ts'

test('whenPageHydrated: resolves immediately when no root was ever created', async () => {
  const out = await Promise.race([
    whenPageHydrated().then((): 'resolved' => 'resolved'),
    new Promise<'timeout'>((r) => setTimeout(() => r('timeout'), 1000)),
  ])
  assert.equal(out, 'resolved')
})
