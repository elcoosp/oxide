// Server runtime APIs — the framework-neutral data layer (spec §9).
//
// This entry is SERVER-ONLY: it re-exports the isomorphic helpers from
// `../shared.ts` plus the content collections (`./content.ts`), which
// read from the filesystem (`node:fs/promises`, `node:crypto`,
// `node:path`). Code that also runs in the browser — route pages,
// islands — must NOT import from here: the browser cannot load a module
// with static `node:` imports, and the dev server would serve this whole
// file to the client. Import the pure helpers from `@oxide-fw/core` (or
// `@oxide-fw/core/shared`) instead; they are the same functions.
//
// Every route module (`page.server.ts`, `layout.server.ts`, `*.server.ts`)
// imports from here. Tag keys are plain strings so compiled stubs, the Rust
// pipeline and user code agree without symbol coordination.

export * from '../shared.ts'
export * from './content.ts'
