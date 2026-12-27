#!/usr/bin/env node
// Closed-loop fresh-HTML load generator (dependency-free).
//
// N concurrent keep-alive workers each issue sequential GETs until the
// timed window closes. Latency is measured from request start to the last
// body byte (full-body, first-byte also recorded), with
// `Accept-Encoding: identity` so no compression work interferes.
// Percentiles use the nearest-rank method over every request in a trial.
// The reported number is the median across trials of each trial percentile.
//
// usage:
//   node benchmarks/fresh-html-load.mjs --url http://127.0.0.1:3455/greeting \
//     --concurrency 32 --duration 3000 --trials 5 [--warmup 200] [--json out.json]

import http from 'node:http'

const args = Object.fromEntries(
  process.argv.slice(2).flatMap((a, i, all) => {
    if (!a.startsWith('--')) return []
    const key = a.slice(2)
    const next = all[i + 1]
    return next && !next.startsWith('--') ? [[key, next]] : [[key, 'true']]
  }),
)

const url = args.url ?? 'http://127.0.0.1:3455/greeting'
const concurrency = Number(args.concurrency ?? 32)
const duration = Number(args.duration ?? 3000)
const warmup = Number(args.warmup ?? 200)
const trials = Number(args.trials ?? 5)

function percentile(sorted, p) {
  if (sorted.length === 0) return NaN
  const rank = Math.ceil((p / 100) * sorted.length)
  return sorted[Math.min(sorted.length - 1, Math.max(0, rank - 1))]
}

function once(href, agent) {
  return new Promise((resolve, reject) => {
    const started = process.hrtime.bigint()
    let firstByte = 0n
    const req = http.get(href, { agent, headers: { 'accept-encoding': 'identity' } }, (res) => {
      firstByte = process.hrtime.bigint()
      let bytes = 0
      res.on('data', (chunk) => {
        bytes += chunk.length
      })
      res.on('end', () => {
        resolve({
          ttfb: Number(firstByte - started) / 1e6,
          total: Number(process.hrtime.bigint() - started) / 1e6,
          status: res.statusCode,
          cache: res.headers['x-oxide-fw-cache'] ?? null,
          timing: res.headers['server-timing'] ?? '',
          bytes,
        })
      })
    })
    req.on('error', reject)
    req.setTimeout(10000, () => {
      req.destroy(new Error('request timeout after 10s'))
    })
  })
}

async function worker(href, endAt, out) {
  const agent = new http.Agent({ keepAlive: true, maxSockets: 1 })
  try {
    while (Date.now() < endAt) {
      const r = await once(href, agent)
      out.push(r)
    }
  } finally {
    agent.destroy()
  }
}

async function trial(href) {
  const collector = []
  const warmAgents = []
  // warmup: one worker, sequential requests (warms the worker pool + JIT)
  const warmAgent = new http.Agent({ keepAlive: true, maxSockets: 1 })
  for (let i = 0; i < warmup; i++) await once(href, warmAgent)
  warmAgent.destroy()

  const endAt = Date.now() + duration
  const startedAt = process.hrtime.bigint()
  await Promise.all(Array.from({ length: concurrency }, () => worker(href, endAt, collector)))
  const elapsedMs = Number(process.hrtime.bigint() - startedAt) / 1e6
  const totals = collector.map((r) => r.total).sort((a, b) => a - b)
  const ttfbs = collector.map((r) => r.ttfb).sort((a, b) => a - b)
  const statuses = {}
  const caches = {}
  for (const r of collector) {
    statuses[r.status] = (statuses[r.status] ?? 0) + 1
    caches[r.cache ?? 'none'] = (caches[r.cache ?? 'none'] ?? 0) + 1
  }
  const phases = { match: [], load: [], render: [] }
  for (const r of collector) {
    for (const m of /(\w+);dur=([\d.]+)/g[Symbol.matchAll](r.timing ?? '')) {
      if (phases[m[1]]) phases[m[1]].push(Number(m[2]))
    }
  }
  const med = (arr) => arr.length ? +percentile([...arr].sort((a, b) => a - b), 50).toFixed(3) : null
  return {
    elapsedMs: +elapsedMs.toFixed(0),
    phaseP50: { match: med(phases.match), load: med(phases.load), render: med(phases.render) },
    requests: collector.length,
    rps: +(collector.length / (elapsedMs / 1000)).toFixed(1),
    p50: +percentile(totals, 50).toFixed(3),
    p95: +percentile(totals, 95).toFixed(3),
    p99: +percentile(totals, 99).toFixed(3),
    ttfbP50: +percentile(ttfbs, 50).toFixed(3),
    ttfbP95: +percentile(ttfbs, 95).toFixed(3),
    ttfbP99: +percentile(ttfbs, 99).toFixed(3),
    statuses,
    caches,
    bytes: collector[0]?.bytes ?? 0,
  }
}

const results = []
for (let t = 0; t < trials; t++) results.push(await trial(url))

const median = (key) => {
  const v = results.map((r) => r[key]).sort((a, b) => a - b)
  return v[Math.floor(v.length / 2)]
}
const summary = {
  url,
  concurrency,
  durationMs: duration,
  trials,
  requestsPerTrial: results.map((r) => r.requests),
  median: {
    rps: median('rps'),
    p50: median('p50'),
    p95: median('p95'),
    p99: median('p99'),
    ttfbP50: median('ttfbP50'),
    ttfbP95: median('ttfbP95'),
    ttfbP99: median('ttfbP99'),
  },
  perTrial: results,
}

console.log(JSON.stringify(summary))
if (args.json) {
  const fs = await import('node:fs')
  fs.writeFileSync(args.json, JSON.stringify(summary, null, 2))
}
