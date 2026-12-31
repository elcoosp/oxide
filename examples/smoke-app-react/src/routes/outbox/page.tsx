// §V2-F14 acceptance fixture: the offline outbox surface. A form wired
// with `enhance` + the real outbox (`@oxide-fw/core`), submitting to a
// `persist` action that appends one line to `.oxide/outbox-inserts.log` —
// the server-side observable the Playwright `offline-outbox.spec.ts`
// acceptance counts (submit offline → flush online → the retried POST
// replays the first execution's bytes with exactly one insert).
//
// The page imports the client modules directly so the bundled boot wires
// the outbox flush listener (`onSwFlushMessage`) beside the form's
// enhance.
import { enhance, outbox } from '@oxide-fw/core'
import { useEffect, useRef } from 'react'

export default function Outbox({ data }: { data?: Record<string, unknown> }) {
  const formRef = useRef<HTMLFormElement>(null)
  useEffect(() => {
    const form = formRef.current
    if (!form) return
    // The outbox arms the offline wire: an offline submit (or a fetch
    // TypeError) enqueues with the `x-oxide-idem` key instead of erroring.
    const dispose = enhance(form, { outbox })
    form.dataset.outboxReady = 'true'
    return dispose
  }, [])
  const lines = (data?.lines as string[] | undefined) ?? []
  return (
    <main data-outbox="">
      <h1>Outbox</h1>
      <form ref={formRef} method="post" action="?/persist">
        <input name="text" defaultValue="" />
        <button type="submit">Send</button>
      </form>
      <ul data-outbox-log="">
        {lines.map((line, i) => (
          <li key={i}>{line}</li>
        ))}
      </ul>
    </main>
  )
}
