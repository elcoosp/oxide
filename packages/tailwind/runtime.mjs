// @oxide-fw/tailwind/runtime.mjs
//
// Runtime bridge invoked by Oxide's tooling pool (crates/jshost). Runs in
// the V8 context — no subprocess. Two exported functions:
//
//   scan({sources, files})           → String[] (candidate class names)
//   build({css, base, candidates})   → { css: String }
//
// Design: docs/design-tailwind-v4.md §4.3.
//
// Only real Tailwind APIs are used:
//   - @tailwindcss/oxide :: Scanner  (Rust scanner, NAPI binding)
//   - tailwindcss       :: compile  (CSS compiler, JS)
//
// The codebase does not reimplement any Tailwind semantics. This file is
// just the glue between Oxide's tooling pool and Tailwind's two packages.

import { Scanner } from '@tailwindcss/oxide'
import { compile } from 'tailwindcss'
import fs from 'node:fs'
import path from 'node:path'
import { createRequire } from 'node:module'

const _require = createRequire(import.meta.url)
/**
 * Health check — the tooling pool calls this once at startup to fail fast
 * if `@oxide-fw/tailwind` isn't installed correctly.
 */
export async function ping() {
  return { ok: true, name: '@oxide-fw/tailwind', version: '0.1.0' }
}

/**
 * Scan sources for Tailwind class-name candidates.
 *
 * `sources` — array of `{base, pattern, negated}` glob sources (Tailwind's
 *             own `SourceEntry` shape). If `files` is provided, they take
 *             precedence and `sources` is only used as the scan root.
 * `files`   — array of `{file?, content?, extension}` changed content
 *             (Tailwind's `ChangedContent` shape). Used for incremental
 *             HMR scans and for scanning in-memory source strings without
 *             touching disk.
 *
 * Returns the deduplicated sorted candidate list.
 */
export async function scan({ sources, files }) {
  const scanner = new Scanner({ sources: sources ?? [] });
  // Two paths, both real:
  //   - `scan()` walks the `sources` globs from disk (the CLI's HMR path
  //     passes the project's src glob here).
  //   - `scanFiles()` scans in-memory `ChangedContent[]` (the test's path
  //     and the HMR incremental path).
  // The earlier [wr104] note claimed `scanFiles()` returned [] in this
  // version of @tailwindcss/oxide — that observation was wrong: it returns
  // the right candidates when `extension` is set. Verified against 4.3.3.
  // Both results are merged so a project with both disk sources and
  // in-memory edits gets a complete list.
  const fromDisk = scanner.scan();
  const fromFiles =
    files && files.length > 0
      ? scanner.scanFiles(files)
      : [];
  const merged = new Set([...fromDisk, ...fromFiles]);
  return Array.from(merged).sort();
}

/**
 * Compile Tailwind CSS from an entry stylesheet plus a candidate set.
 *
 * `css`        — the entry stylesheet, typically `@import "tailwindcss";`
 *                plus optional `@theme {}` customizations.
 * `base`       — directory the entry lives in, for resolving user-land
 *                relative `@import`s. Tailwind's own package imports are
 *                resolved from `@oxide-fw/tailwind`'s install location.
 * `candidates` — class names collected by `scan()` (or by the CLI's graph).
 *
 * Returns `{ css: string }` — the full generated stylesheet. The CLI then
 * runs this through `LightningCssBackend` for browser targeting, prefixing,
 * and minification.
 */
export async function build({ css, base, candidates }) {
  const compiler = await compile(css, {
    base,
    loadStylesheet: async (id, importBase) => {
      const resolved = resolveStylesheet(id, importBase ?? base)
      return {
        path: resolved,
        base: path.dirname(resolved),
        content: fs.readFileSync(resolved, 'utf-8'),
      }
    },
  })
  return { css: compiler.build(candidates ?? []) }
}

/**
 * Resolve a stylesheet `@import` to an absolute filesystem path.
 *
 * Tailwind's own stylesheet imports (`@import "tailwindcss"`,
 * `@import "tailwindcss/preflight"`, etc.) resolve to the `tailwindcss`
 * package's own install location — which is the `@oxide-fw/tailwind` package's
 * `node_modules/tailwindcss/` directory. User-land imports (`@import "./x.css"`)
 * resolve relative to `base`. Bare package imports (`@import
 * "@scope/pkg/tokens.css"`) resolve through Node's module resolution from
 * `base` — the same way JS bare imports resolve — honoring the target
 * package's `exports` map (e.g. `@rdm-studio/ui/tokens.css` →
 * `packages/ui/dist/style.css`). Without this, any workspace package's
 * shared stylesheet was unresolvable and the build failed with ENOENT on a
 * path that never exists (`<base>/@scope/pkg/...`).
 */
function resolveStylesheet(id, base) {
  if (id === 'tailwindcss' || id.startsWith('tailwindcss/')) {
    const relative =
      id === 'tailwindcss'
        ? 'index.css'
        : id.endsWith('.css')
          ? id.slice('tailwindcss/'.length)
          : `${id.slice('tailwindcss/'.length)}.css`
    return _require.resolve(`tailwindcss/${relative}`)
  }
  // Bare package import (not relative, not absolute): resolve through
  // node_modules from the importing file's directory, honoring `exports`.
  // Falls back to the plain relative join so a missing package still
  // surfaces as the familiar ENOENT on `<base>/<id>`.
  if (!id.startsWith('.') && !id.startsWith('/') && !id.startsWith('file:')) {
    try {
      return _require.resolve(id, { paths: [base] })
    } catch {
      // fall through to the relative resolution below
    }
  }
  return path.resolve(base, id)
}

/**
 * Convert a `file://` URL to a filesystem path. Uses `URL.pathname` directly
 * to avoid relying on `node:url`'s `fileURLToPath` — the tooling pool's V8
 * host provides `node:path` and `node:fs` (used by other tooling modules)
 * but `node:url` isn't part of the tested surface.
 */
function decodeFilePath(url) {
  let p = url.pathname
  try {
    p = decodeURIComponent(p)
  } catch {
    // leave encoded — exotic path; rare
  }
  // Windows: strip the leading `/` before `C:/...`
  if (/^\/[A-Za-z]:/.test(p)) p = p.slice(1)
  return p
}
