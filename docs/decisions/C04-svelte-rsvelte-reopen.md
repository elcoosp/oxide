# 2026-12-10

## C04 re-opened — rsvelte arm: SPIKED-KEEP, WIRED (WP V2-C04 reopen)

**Dependency arm (§0b).** `rsvelte_svelte_compile` git-pinned at
`73e43d6692691bcac63455ced4325ba69b1b5909` (baseballyama/rsvelte —
active upstream, parity-gated against official svelte `5.59.1`, not on
crates.io, pins its own forked oxc stack). It replaces `svelte-compiler
0.1.4` (themixednuts/svelte, stale since 2026-03) as the engine shipped
in release binaries, behind the mutually exclusive feature
`native-svelte-rsvelte` (enabling both svelte features is a
`compile_error!` in `crates/compiler/src/native/mod.rs`). The incumbent
backend stays available for A/B through the same seam; the release
recipe (`just release-build`, `.github/workflows/release-binaries.yml`)
builds `native-svelte-rsvelte`, not `native-svelte`.

**Spike pins (`crates/compiler/tests/svelte_rsvelte_spike.rs`, probed
against the pinned rev 2026-12-10).**
- Runes (`$state`/`$derived`/`$props`) compile for both targets;
  `Generate::Dom|Ssr` → `Target::Client|Server`.
- `<script lang="ts">` compiles (rsvelte lowers types itself).
- CSS: rsvelte injects only per-component
  (`<svelte:options css="injected" />`); it otherwise returns `css`
  separately. The adapter recompiles with that option synthesized when
  a stylesheet comes back, reproducing the worker's forced
  `css: 'injected'` (style text inside the emitted JS, no artifact).
- Warnings pass through (`css_unused_selector`, …).
- Legacy: `export let` rejects upstream as `legacy_export_invalid`;
  the adapter classifies it `CMP-SVT-002`. `on:click` is NOT rejected
  upstream (compiles in runes mode with `event_directive_deprecated`).

**Fallback (M2).** `crates/cli/src/precompile.rs`: under
`Backend::Auto`, a `CMP-SVT-002` native rejection falls back to the
Node pool for that file (loud warn); under `Backend::Native` it stays
a hard failure. Oxide's own scaffolds/examples were migrated to runes
(`$props()`); one legacy fixture remains in the CLI fallback pins.

**Version pairing (found by the cold equiv run, 2026-12-11).** rsvelte
targets svelte 5.59.1 and emits `import "svelte/internal/init-operations"`,
which does not exist in svelte 5.57.3 — a cold native build against
5.57.3 fails at bundle resolution (the equiv harness initially hid this
behind the previous backend's warm CAS; the script now cleans the app's
dist/.oxide per backend). Workspace svelte deps were bumped
`^5.57.3 → ^5.59.1` (lock resolves 5.60.2): the native backend requires
svelte ≥5.59 at runtime; the Node pool path is unaffected. Cold equiv
after the bump: **green** (`scripts/compiler-equiv.sh svelte`,
normalized HTML identical; island spec remains CI-owned).

**Measured (2026-12-11, this host, release binary).** Synthetic
500-component Svelte app, cold builds, median of 3: Node pool 14.36s vs
rsvelte native 12.38s (**1.16×** whole-build — the G2 ≥3× gate is **not**
met at whole-build level; bundling dominates). Compile-only on the same
500 files: rsvelte 0.01–0.02s vs Node svelte/compiler 0.07–0.15s
(~5–7×, ~0.1s absolute). Recorded in `benchmarks/report.md`'s G2 row;
the engine is kept on upstream-health/parity grounds, not on a 3× claim.

**Known limits / kill criteria.** rsvelte pins toolchain 1.100.0
upstream, but the pinned rev compiles on the workspace MSRV:
`cargo +1.98.0 check -p oxide-fw-compiler --features
native-svelte-rsvelte --all-targets` and the CLI (`--no-default-features
--features native-svelte-rsvelte`) both pass (measured 2026-12-10).
Getting there required path-writing two inherited dependencies
(`crates/core-wasm`, `crates/cli`) whose `default-features` overrides
cargo 1.98 refuses to parse — behavior-identical spellings.
No `dev`/`hmr` output in the simple entry (the seam passes
`dev: false` today). SSR runtime untouched (E13). Re-evaluate if the
equiv harness (`scripts/compiler-equiv.sh svelte`) goes red and is not
adapter-fixable, build cost blows up, or the measured G2 cold-build
speedup lands under ~1.5× — any of these → feature off, `auto` → Node
pool (D26 escape hatch), zero deployment risk.
