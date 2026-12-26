import react from '@oxide-fw/react'
import { defineConfig } from '@oxide-fw/core'

// The §V2-E02 type-fixture app. The CI typecheck step runs the REAL
// typegen over this tree (`oxide routes --root tests/types/app` writes
// `app/.oxide/types/routes.d.ts` from the scanner + the declaring
// `page.server.ts` modules below) and then `tsc -p tests/types --noEmit`
// over the specs that consume the generated surface. The config is the
// smoke app's minimal shape: one adapter, the default routes dir.
export default defineConfig({
  framework: react,
  manifest: {
    name: 'Oxide Type Fixture',
    shortName: 'TypeFixture',
    startUrl: '/',
    display: 'standalone',
  },
})
