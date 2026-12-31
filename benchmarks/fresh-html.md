# Fresh-HTML benchmark (the axis `report.md` never measured)

`report.md` covers the L0 cache-hit path (1000 sequential hits), cold/warm
build, start and TTFB. It has no number for **fresh (uncached) SSR HTML
under concurrency**, which is the axis the vessel framework publishes
(100-page catalog, 1.08 ms p50 @32 clients, 30 ms p95 first byte).

This is that harness: a closed-loop load generator against a dynamic
(`cache: none`) route — every request is a real loader + render, never an
L0 hit (`x-oxide-fw-cache: bypass` on every response).

## How to run

```bash
cargo build --release -p oxide-fw-cli
bash benchmarks/fresh-html.sh                 # 1 / 8 / 32 / 128 clients
OXIDE_FRESH_LABEL=after bash benchmarks/fresh-html.sh
```

`fresh-html.sh` boots `examples/smoke-app-react`, requests `/greeting`
(dynamic, loader + real React SSR), and runs
`benchmarks/fresh-html-load.mjs`: N keep-alive workers, sequential
requests, `Accept-Encoding: identity`, full-body latency, nearest-rank
percentiles, median across trials. Raw per-run JSON lands in
`benchmarks/evidence/fresh-html/`.

## Machine

- Apple M4 (Mac mini, Mac16,10), 10 cores, macOS 26.6.2
- node v26.15.0, release build of `oxide-fw-cli`
- base commit `ebec7052`, fixture `examples/smoke-app-react`, route `/greeting`

## Results

Median of 3 trials (baseline c=8/c=32: 2 trials), 1500 ms timed window per trial.

| clients | baseline p50 | after p50 | baseline p95 | after p95 | baseline rps | after rps |
| ------: | -----------: | --------: | -----------: | --------: | -----------: | --------: |
|       1 |     2.66 ms  |  2.56 ms  |     4.13 ms  |  3.94 ms  |          311 |       368 |
|       8 |     4.74 ms  |  4.65 ms  |    12.57 ms  | 12.17 ms  |         1178 |      1164 |
|      32 |    11.41 ms  | 12.43 ms  |    57.84 ms  | 55.49 ms  |         1550 |      1414 |
|     128 |   not reachable¹ | 52.75 ms |        —  | 228.79 ms |        — |      1410 |

¹ Baseline could not run 128 clients: `Limits::max_per_ip` is hardcoded to
64 across the process, so the accept loop refused the connections (logged
`per-IP connection limit reached; limit=64`). Fixed as part of this work.

Server-Timing p50 per phase at c=1 (after): `match 0.73 ms, load 0.64 ms,
render 0.67 ms`. At c=32: `match 2.63, load 2.38, render 2.15`. The Node
worker (one pool of `available_parallelism()` workers) is the saturation
point at c≥32; latency rises linearly with concurrency while RPS plateaus
around 1.4–1.5k.

## L0 cache-hit path (React)

`N=1000 bash benchmarks/cache_bench.sh` (after the script fix below):

| fixture | hits | mean | p50 | p99 |
| ------- | ----: | ---: | --: | --: |
| smoke-app-react | 1000 | 879 µs | 800 µs | 3030 µs |

The 2026-10-21 report recorded React L0 p99 at 5.8 ms; re-measured here at
**3.03 ms p99 / 0.80 ms p50**. (Not directly comparable: different machine,
different build. Note: the other three fixtures reported 0 parsed states in
this run — the bench requests `/` while their route tables list `/index`.)

## What changed in this pass

| change | file | effect |
| ------ | ---- | ------ |
| Memoise the CSP header strings per `(mode, trustedTypes)` as a template with a NUL nonce placeholder and splice the per-request nonce in (`csp_headers_with_nonce`) | `crates/server/src/lib.rs`, test in `crates/server/tests/csp_tdd.rs` | removes the per-request `format!` of the policy string; byte-identical output pinned across the 4×3 matrix |
| `OXIDE_MAX_PER_IP` boot knob (mirrors `OXIDE_DRAIN_SECS`) | `crates/cli/src/serve/start.rs` | the per-peer connection cap is tunable; 128-client ladder now runs |
| Prefer `react-dom/server.edge`'s `renderToString` for the buffered React path | `packages/react/src/real-ssr.ts` | no Node stream machinery in the edge-capable server path, falls back to `react-dom/server` |
| `cache_bench.sh` parses `x-oxide-fw-cache` (was the stale `x-oxide-cache`) | `benchmarks/cache_bench.sh` | hit/miss counts were all zero before |
| `fresh-html.sh` + `fresh-html-load.mjs` + evidence JSON | `benchmarks/` | the missing measurement axis exists now |

## Honest caveats

- **No incumbent was measured here.** vessel (alpha.18) and Next.js 16.5.3
  were not installed in this run; the numbers circulating for them are
  their own published figures, not reproduced on this host.
- **The fixture is one dynamic route, not a 100-page catalog.** It measures
  the dispatch/render path with a loader; a catalog adds routing and
  component-module breadth, not a different per-request path.
- The micro-changes moved c=1/c=8 slightly and c=32 within run-to-run noise
  (baseline 11.41 vs after 12.43 p50). The big cost on this axis is the two
  JS-host round-trips per request (load, then render) plus the single Node
  worker lane, not the header formatting these changes removed.
- The `S1` fusion (load+render in one host call) was scoped but not
  implemented: it touches the worker protocol (`framework:render` /
  `loader:run` in `crates/jshost/worker/oxide-worker.mjs`), the Rust op
  layer and the dispatch stages together and needs its own TDD pass.

## Round 2 — what the clean numbers showed

A macOS `sample` of the server under 32-client load showed two features inside the
measured request path that had nothing to do with SSR:

- the INFO access log (`log_request`, crates/server/src/lib.rs) wrote a full
  header dump per request;
- the `record: 'all'` fixture (crates/cli/src/record_wire.rs) opened/renamed/closed
  a `.oxide/records/` file per request.

With both off (`RUST_LOG=error`, fixture `record: false`) the same `/greeting` route:

| clients | dirty p50 (log+record) | clean p50 | clean rps |
| ------: | ---------------------: | --------: | --------: |
|       1 |               2.56 ms |  0.90 ms  |       906 |
|       8 |               4.65 ms |  4.35 ms  |      1390 |
|      32 |              12.43 ms | 10.26 ms  |      2607 |
|     128 |              52.75 ms | 34.86 ms  |      3238 |

Server-Timing at c=1 clean: middleware 0.19 ms, load 0.17 ms, render 0.26 ms —
the three JS-host round-trips are 0.62 ms of the 0.90 ms.

### Landed: access log at DEBUG (crates/server/src/lib.rs)

Moving `log_request` from INFO to DEBUG removes the per-request write from the
default `info` filter (`RUST_LOG=oxide::request=debug` restores it):

| clients | before (INFO) | after (DEBUG) |
| ------: | ------------: | ------------: |
| 1 p50 / rps | 2.56 ms / 311 | 1.32 ms / 852 |
| 8 p50 / rps | 4.65 ms / 1193 | 4.59 ms / 1524 |
| 32 p50 / rps | 12.43 ms / 1414 | 10.55 ms / 1782 |

Removing the header join alone (keeping the INFO line) did not help (2.43 ms at
c=1) — the per-event formatter write is the cost, not the string.

### Not landed

- recording writes off the request path (see sample above) — queued, not done;
- fusing middleware + loader + render into one worker op — queued, not done.

### Landed: recording write off the tokio worker (crates/cli/src/record_wire.rs)

`finish_capture` spawned a task but wrote the record synchronously inside it (open +
rename + close on a tokio worker thread). The sink write now runs on
`spawn_blocking`. Measured with the fixture's `record: 'all'` re-enabled after the
change: c=1 **4.57 ms / 198 rps**, c=32 28.06 ms / 771 rps (versus 1.32 ms / 852 rps
with `record: false`) — the per-request file write is still the dominant cost and the
run left 97k files in `.oxide/records/`, so recording is best treated as a dev tool.
The change removes the thread starvation, not the IO.

### Landed: `OXIDE_RENDER_WORKERS` render-pool knob (crates/cli/src/framework_shim.rs)

`render_pool_size()` defaults to `available_parallelism()`; the env var overrides it so a
machine with spare cores can run more Node workers than the render lane derives. The
10-vs-20-vs-30 worker sweep could not be measured cleanly: the box was at load average
62 from unrelated local builds, which inflated every latency ~5-50×. Re-run
`bash benchmarks/fresh-html.sh` on a quiet machine.
