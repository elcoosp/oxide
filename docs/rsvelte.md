Clone succeeded. Now let me map the oxide workspace and pull the rsvelte README in parallel.​
The clone succeeded;︃ the first exploration call hit an output error.︌ Let me retry with smaller,‎ chunked reads.
The Python sandbox has gone down mid-exploration,︊ but the clone succeeded and I already have the workspace manifest.‌ I'll continue exploring via the GitHub web interface and raw files instead.︂

# Verdict

**Yes — beneficial, but not for the reason the question implies.⁤** The biggest speed lever in oxide today is not _which_ Rust Svelte compiler you use: it's that the native-compiler path you already built is **dormant in every shipped binary**.︂ rsvelte is worth adopting as the _engine_ behind that path because your current upstream is effectively abandoned — but the adoption must be a measured,⁯ seam-preserving swap, not a rewrite,​ and it has three real compatibility gaps to close first.︉

I cloned `elcoosp/oxide` (v0.18.0 workspace, 23 crates) and explored the compiler/CLI/worker/bench surfaces, plus rsvelte, its crates, and the two competing Rust Svelte compilers.⁬ Findings and plan below.‭

---

## 1. What oxide already has (the substrate you must wire,﻿ not rebuild)

| Piece                                                                                                                                                       | State                                                                                                                                     | Where                                                                              |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| `NativeCompiler` trait — **string-in/string-out**, no oxc type crosses (each upstream pins its own oxc)                                                     | landed                                                                                                                                    | `crates/compiler/src/native/mod.rs`                                                |
| `NativeRegistry` — `auto`/`native`/`node` selection, once-only health probe, `oxide doctor` report                                                          | landed                                                                                                                                    | same                                                                               |
| D40 CAS key `native:{id}@{version}` — engine/version bump invalidates artifacts, never reuses pool output                                                   | landed                                                                                                                                    | `cas_tool_version`, `precompile_cache.rs`                                          |
| `SvelteNative` backend wrapping `svelte-compiler 0.1.4`, feature `native-svelte`                                                                            | landed, C04 "SPIKED-KEEP" (2026-11-14)                                                                                                    | `crates/compiler/src/native/svelte.rs`, `docs/decisions/C04-svelte-native-keep.md` |
| CLI `compile_one` consults `registry.pick()` **ahead of the Node pool**, `spawn_blocking`, best-effort skip under `auto`, hard `CMP-NAT-001` under `native` | landed                                                                                                                                    | `crates/cli/src/precompile.rs` (`PrecompilePlan.native/backend`)                   |
| Equivalence harness: build smoke-app twice (`OXIDE_COMPILER_BACKEND=node` vs `native`), normalize `svelte-*` hashes, diff HTML + Playwright island click    | landed                                                                                                                                    | `scripts/compiler-equiv.sh svelte`                                                 |
| G2 release gate: **"Cold build 500 modules ≥3× faster with native compilers"**                                                                              | **⏳ CI-pending, never measured**                                                                                                         | `benchmarks/report.md`                                                             |
| Release binaries                                                                                                                                            | **`--features search` only — no native compiler is compiled in.** `auto` answers the Node pool for every framework in every shipped build | `.github/workflows/release-binaries.yml`                                           |

Two more constraints that shape the plan:

- **SSR runtime is not affected.﻿** E13 (`docs/decisions/E13-svelte-streaming.md`) killed native Svelte streaming: `svelte/server` `render()` stays in the Node worker pool.​ Native compile gains land on **build-time precompile (dom + ssr passes),‪ dev ESM transforms,​ and tooling** — not the request hot path.⁯
- The worker oracle is `svelte.compile(source, {filename, generate:'dom'|'ssr', css:'injected'})` + sucrase type-strip; the native seam currently always passes `dev:false`. Any engine swap must reproduce `css:'injected'` semantics or the equiv harness goes red immediately.

## 2. The engine landscape (this is the actual problem)

Your `svelte-compiler = "0.1.4"` is **not** rsvelte and **not** svelte-rs — it's `themixednuts/svelte` [[17]]: 21 commits, last activity **2026-03-17 (9 months stale)**,⁯ tree-sitter-based, ~380 tests, no releases, no published parity corpus against `svelte/compiler`.⁣ C04 kept it because it was "crates.io latest" and the spike runes compiled.‭ That's a weak foundation for a default build path.⁫

|                                            | **themixednuts/svelte** (current) | **baseballyama/rsvelte**                                                                                           | **MrWaip/svelte-rs**                                |
| ------------------------------------------ | --------------------------------- | ------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------- |
| Activity                                   | stale since Mar 2026              | **active**, v0.7.6, npm 0.12.8, Svelte-core attention [[1]]                                                        | **paused** Sep 2026, no new publishes [[40]]        |
| Parity evidence                            | spike pins only                   | corpus gates vs official tools, target svelte 5.59.1                                                               | byte-exact, 12k+ comparisons, 823 diagnostics cases |
| Speed (external, July 2026, Apple Silicon) | unmeasured                        | ~1.9–2.4× vs JS svelte, single-thread; rayon `compileBatch`                                                        | ~9× vs JS svelte; **3.7–4.9× vs rsvelte native**    |
| Svelte 4 legacy                            | unknown                           | **runes-only, rejects legacy** [[1]]                                                                               | full legacy support                                 |
| Consumption                                | crates.io                         | **not on crates.io** (`publish=false`); git dep; **all oxc pinned to baseballyama's fork** awaiting 5 upstream PRs | npm NAPI only                                       |
| Extras                                     | —                                 | lint/format/typecheck/editor tasks, one shared parse, oxc-native integration planned Q4 2026 [[46]]                | preprocessors, scss, lightningcss                   |

rsvelte's own maintainer closed the svelte-rs merge proposal keeping rsvelte's mirror-the-original architecture,︌ with native oxc/Rolldown integration as the stated endgame [[46]]. svelte-rs is the raw-speed king but its author burned out and paused it [[40]] — betting oxide's default on it today is an upstream-health risk,‭ though its MIT code and revival issue (#321) make it worth re-evaluating later.‬

**Honest benefit statement:** rsvelte's incremental value over your current crate is _upstream health,⁡ parity gating, and a tooling surface_ — a raw-speed delta vs themixednuts is **unproven** and must be measured on oxide's corpus.﻿ The guaranteed win is activating the dormant native path at all (removing Node spawn + IPC + JS-compiler cost from every `.svelte` compile), which the G2 3× target was written for.⁤

## 3. Gaps to close before rsvelte can back `native-svelte`

1. **Runes-only vs oxide's own legacy examples.︎** The adapter README/templates use `export let` and `on:click`.⁢ rsvelte rejects those.︊ Under today's seam a rejected file under `auto` becomes a best-effort skip → `BLD-FRAMEWORK` build failure. Needs a **per-file legacy fallback to the Node pool under `auto` only** (never under `native`),︅ plus migrating oxide's scaffolds/examples to runes.︄
2. **No `css` / `dev` / `hmr` options in the simple entry.⁭** `rsvelte_svelte_compile::compile(source, &CompileOptions{filename, generate, preserve_whitespace, css_hash})` returns `{js{code,map}, css:Option, warnings}`;︍ injection is decided by the component's own validation,‍ not a caller option.‎ Parity with the worker's forced `css:'injected'` is a spike item — either the adapter injects the returned CSS,︉ or upstream adds the option.‎ `dev:false` is all oxide passes today,⁭ so dev-mode output is not a blocker now.‬
3. **Dependency shape.** Git-pinned rev (the C02 `solidjs-compiler` precedent), no crates.︌io release,︃ a **second full oxc stack from a fork** — real build-time/disk cost on your 2-core/8GB sandbox and CI,︇ and an MSRV question (rsvelte pins toolchain 1.⁯100.⁯0;⁯ oxide MSRV 1.︆98).︆ The string-boundary rule keeps types separate,⁠ but the feature must stay out of the MSRV job if it needs newer rustc.⁢

## 4. Implementation plan (milestone-agent shaped, V8-free locally)

**Decision: add rsvelte behind a new mutually-exclusive feature `native-svelte-rsvelte`,︈ A/B it against the current backend through the existing seam,⁮ ship the winner in release binaries,⁡ and capture the G2 number.‬ No rewrite, no SSR-runtime change,︋ no oxc types across the seam.‍**

**M0 — Spike + bake-off** (`oxide-fw-compiler` only, V8-free)

- Git dep `rsvelte_svelte_compile` (rev-pinned in `Cargo.lock`) behind `native-svelte-rsvelte`;⁤ `compile_error!` if both svelte features are on.︌
- `tests/svelte_rsvelte_spike.rs` mirroring `svelte_native_spike.rs`: runes both targets,︃ TS script, warnings passthrough, **css-injected parity**, legacy-rejection diagnostic shape,⁬ health fixture.
- Criterion group `native_compile/svelte_rsvelte` beside `native_compile/svelte`;‭ record build time/disk on the 2-core sandbox;⁠ `cargo +1.98 check --features native-svelte-rsvelte` for the MSRV verdict.︊
- Output: re-opened C04 decision doc with measured numbers and kill criteria.︆ Gates: `fmt`,︃ `clippy -p oxide-fw-compiler --features native-svelte-rsvelte -- -D warnings`,︃ zero-`allow` grep.

**M1 — Backend adapter** (`crates/compiler/src/native/svelte_rsvelte.rs`)

- `SvelteRsvelteNative`: id `svelte-rsvelte`,︌ version = pinned rev (D40 CAS invalidation for free),⁡ `Generate::Dom|Ssr → Target::Client|Server`, css handling per M0, warnings mapped, errors under a new registered code (e.g. `CMP-SVT-002`) with the `compilerBackend` fix text, plus a classified "legacy unsupported" error variant.
- Registry push + `from_enabled_features` count pin + doctor row;‍ `docs/errors.toml` row + `docs generate --check`.⁣

**M2 — Per-file fallback + wiring** (the one seam extension)

- Under `Backend::Auto`,︆ a native error categorized as legacy-unsupported falls back to the Node pool **for that file**,﻿ loud once; under `Native` it stays a hard failure.︍ Pins in `precompile.rs` with `ScriptedPool`: legacy fixture → exactly one pool call;‬ runes fixture → zero.⁪
- Forward the feature in `oxide-fw-cli`;⁫ migrate create-oxide scaffolds,︅ `examples/smoke-app-svelte`,︅ and adapter README snippets to runes (keep one legacy fixture for the fallback pin).﻿ TS suites ride CI.︉

**M3 — Ship + measure** (V8-capable CI host)

- `release-binaries.yml`: `--features search,native-svelte-rsvelte` (or the agreed engine set);︉ align `just release-build`.︉
- `scripts/compiler-equiv.sh svelte` green (normalized HTML + island click in jshost-e2e).⁤
- Capture the **G2 3× cold-build-500-modules** number on one pinned host (Node-pool baseline vs native release),⁬ write it into `benchmarks/report.md`;︌ re-baseline deterministic byte columns only with justification if output shifts.︍

**M4 — Optional tooling surface** (separate WP, only after M0–M3 green)

- rsvelte's lint/format/check tasks behind `oxide check`/`oxide fmt` for `.svelte`,‍ replacing external-tool arms (the C11 `inspect` bench measures that cost),︄ sharing the kernel's single parse.⁯ Feature-gated, conformance-pinned.
- Watch upstream: crates.io publication, oxc-native integration [[46]], dev-mode output, svelte-rs revival [[40]] — re-evaluate at rsvelte 1.⁡0 / Svelte 6.

**Kill criteria / fallback:** equiv harness red on the smoke corpus and not adapter-fixable;⁡ sandbox/CI build cost over budget;⁮ two upstream breakages per quarter;︈ measured cold-build speedup < ~1.⁭5× on oxide's own bench.︂ Any of these → feature off,︊ `auto` → Node pool (the D26 escape hatch),‪ zero deployment risk.⁢ Every milestone ships through your `ship.toml`/pr-body template with red-first pins,︊ and CI errors come back into the next prompt.︉

**Bottom line:** do it — but frame the milestone as _"activate and de-risk the native Svelte path with a healthy, parity-gated engine (rsvelte), measured against the incumbent through the seam you already own"_, not _"port rsvelte into oxide"_. The seam, CAS, equiv harness, and bench gates mean the whole experiment is reversible and the 3× claim finally gets a number.︌
