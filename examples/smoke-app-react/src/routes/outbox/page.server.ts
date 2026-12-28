// §V2-F14 acceptance fixture server module: the `persist` action appends
// one line to `.oxide/outbox-inserts.log` (the server-side observable the
// offline-outbox acceptance counts), and the loader reads it back so the
// page renders the current insert list.
import { defineAction } from '@oxide-fw/core/server'
import { appendFileSync, readFileSync, mkdirSync } from 'node:fs'
import { join } from 'node:path'

const log = () => {
  const dir = join(process.env.OXIDE_ROOT ?? process.cwd(), '.oxide')
  mkdirSync(dir, { recursive: true })
  return join(dir, 'outbox-inserts.log')
}

export const actions = {
  persist: defineAction({
    run: async ({ input }: { input: Record<string, string> }) => {
      const text = String(input?.text ?? '').trim()
      appendFileSync(log(), `${new Date().toISOString()} ${text}\n`)
      return { ok: true, received: text }
    },
  }),
}

export async function load() {
  let lines: string[] = []
  try {
    lines = readFileSync(log(), 'utf8').split('\n').filter(Boolean)
  } catch {
    lines = []
  }
  return { lines }
}
