#!/usr/bin/env bash
# §21 fresh-HTML benchmark: the axis benchmarks/report.md never measured.
#
# Requests a dynamic (cache: none) route through a closed-loop load
# generator (benchmarks/fresh-html-load.mjs) so every request is a real
# load + render — no L0 hit. Reports p50/p95/p99 at a concurrency ladder,
# median across trials of each trial percentile.
#
# Requires: a built CLI (cargo build --release -p oxide-fw-cli) and node.
# The fixture's dynamic route is /greeting on smoke-app-react; override
# OXIDE_FRESH_APP / OXIDE_FRESH_PATH for another app.
set -uo pipefail
set +m

ROOT=$(cd "$(dirname "$0")/.." && pwd)
PROFILE="${OXIDE_BENCH_PROFILE:-release}"
CLI="${OXIDE_CLI:-$ROOT/target/$PROFILE/oxide}"
APP="${OXIDE_FRESH_APP:-$ROOT/examples/smoke-app-react}"
ROUTE="${OXIDE_FRESH_PATH:-/greeting}"
PORT="${OXIDE_FRESH_PORT:-3470}"
DURATION="${OXIDE_FRESH_DURATION:-1500}"
TRIALS="${OXIDE_FRESH_TRIALS:-3}"
WARMUP="${OXIDE_FRESH_WARMUP:-100}"
CONCURRENCIES="${OXIDE_FRESH_CONCURRENCY:-1 8 32 128}"
OUT="${OXIDE_FRESH_OUT:-$ROOT/benchmarks/evidence/fresh-html}"
LABEL="${OXIDE_FRESH_LABEL:-fresh}"

fail() { echo "fresh-html: $*" >&2; exit 1; }
[ -x "$CLI" ] || fail "build the CLI first: cargo build --release -p oxide-fw-cli"
[ -d "$APP" ] || fail "fixture app missing: $APP"
command -v node >/dev/null 2>&1 || fail "node is not on PATH"

mkdir -p "$OUT"

if [ ! -d "$APP/dist" ]; then
    "$CLI" build --root "$APP" >/dev/null 2>&1 || fail "build failed for $APP"
fi

cleanup() {
    [ -n "${SERVER_PID:-}" ] && kill "$SERVER_PID" 2>/dev/null
    wait "${SERVER_PID:-}" 2>/dev/null
}
trap cleanup EXIT

# OXIDE_MAX_PER_IP: the default per-peer connection cap is 64, below the top
# rung of the ladder; raise it for the run (the knob is honoured at boot).
OXIDE_MAX_PER_IP=1024 "$CLI" start --root "$APP" --port "$PORT" >/dev/null 2>&1 &
SERVER_PID=$!

ready=0
for _ in $(seq 1 300); do
    if curl -sf -o /dev/null "http://127.0.0.1:$PORT/_oxide/ready" 2>/dev/null; then ready=1; break; fi
    sleep 0.2
done
[ "$ready" = 1 ] || fail "the server never answered /_oxide/ready"

printf '%-12s %8s %8s %8s %8s %8s\n' "concurrency" "rps" "p50(ms)" "p95(ms)" "p99(ms)" "ttfbP50"
for c in $CONCURRENCIES; do
    json="$OUT/$LABEL-c$c.json"
    node "$ROOT/benchmarks/fresh-html-load.mjs" \
        --url "http://127.0.0.1:$PORT$ROUTE" \
        --concurrency "$c" --duration "$DURATION" --trials "$TRIALS" \
        --warmup "$WARMUP" --json "$json" >/dev/null || fail "load run failed at c=$c"
    python3 - "$json" "$c" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
m = d["median"]
print(f"{sys.argv[2]:<12} {m['rps']:>8} {m['p50']:>8} {m['p95']:>8} {m['p99']:>8} {m['ttfbP50']:>8}")
PY
done
echo "evidence: $OUT/$LABEL-c*.json"
