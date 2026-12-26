# tests/types — the V2-E02 type fixture

A `tsc --noEmit` fixture over the REAL generated `routes.d.ts`
(`docs/spec-v0.2-draft.md` §V2-E02 Tests: "a `tsc --noEmit` fixture
(`tests/types/`) with `// @ts-expect-error` lines proving wrong params,
missing params and wrong search types are rejected").

## How it works

1. **Typegen** runs the real scanner + delegating typegen over the fixture
   app (`app/`, two routes: `/` and `/blog/[slug]`, both declaring an
   `export const searchSchema` Standard Schema V1 value):

   ```bash
   oxide routes --root tests/types/app   # writes app/.oxide/types/routes.d.ts
   ```

2. **tsc** checks the specs against the generated declarations:

   ```bash
   cd tests/types && npm install && npx tsc -p tsconfig.json --noEmit
   ```

   Exit 0 means every `// @ts-expect-error` line carried a REAL error (a
   wrong param name, a missing param, a wrong search value type, an unknown
   search key) and every unannotated call compiled.

## What is covered

- `specs/core.ts` — the generated `href` overloads: correct usages compile;
  wrong params, missing params, wrong search value types and unknown search
  keys are rejected exactly where annotated; the `Search<R>` module
  augmentation is typed.
- `specs/react.ts`, `specs/vue.ts`, `specs/svelte.ts`,
  `specs/solid.ts` — each adapter package's typed navigation surface
  (`Link` twins + the `href`/`goto`/`parseSearch` re-exports) compiles with
  the correct usage.

## CI

The `type-fixture` job (`.github/workflows/ci.yml`) builds the CLI, runs
the typegen command over the app, installs this package's devDependencies
and runs `tsc --noEmit` — the fixture failing anywhere fails the pipeline.
