//! V2-F14: the server idempotency wire's price bench — the store roundtrip
//! the replay path pays (`put` on the first execution, `get` on every
//! replay) and the full `around_dispatch` composition (miss → run →
//! store) against the boot's L1 memory tier. The replay's price is one
//! moka lookup — the number that keeps the wire off the hot path's
//! critical shape (the outbox's flush POSTs are rare; the store must cost
//! nanoseconds when a client re-sends the same key).
//!
//! Run with `cargo bench -p oxide-fw-cli --features bench-util --bench
//! idem_wire` (the bench-util opt-in keeps plain `cargo test` off
//! criterion).

use std::sync::Arc;

use criterion::{Criterion, criterion_group, criterion_main};

use oxide_fw_cli::idem_wire::{L1IdempotencyStore, around_dispatch};
use oxide_fw_dispatch::idem::IdempotencyStore;

fn fixture_store() -> Arc<dyn IdempotencyStore> {
    Arc::new(L1IdempotencyStore::new(Arc::new(
        oxide_fw_cache::TieredCache::new(64 * 1024 * 1024),
    )))
}

fn fixture_response() -> oxide_fw_server::OxideResponse {
    oxide_fw_server::OxideResponse::new(200, "queued".to_string())
        .with_header("content-type", "text/plain; charset=utf-8")
}

fn bench_idem_wire(c: &mut Criterion) {
    let store = fixture_store();
    let resp = fixture_response();

    let mut group = c.benchmark_group("idem_wire");

    // The store path's own cost: mapping the executed response onto the
    // tier's `Entry` (the 24 h policy, the wall-clock `stored_at`) and
    // inserting.
    group.bench_function("store_put", |b| {
        let mut n: u64 = 0;
        b.iter(|| {
            n += 1;
            let stored = oxide_fw_dispatch::idem::StoredResponse {
                status: 200,
                headers: vec![("content-type".into(), "text/plain".into())],
                body: b"queued".to_vec(),
            };
            let _ = store.put(
                &format!("idem:bench-put-{n}"),
                &stored,
                oxide_fw_dispatch::idem::IDEM_TTL_SECS,
            );
        })
    });

    // The replay path's cost: one moka lookup + the freshness check + the
    // shape mapping (a warm key re-inserted before every read).
    group.bench_function("store_get_hit", |b| {
        let stored = oxide_fw_dispatch::idem::StoredResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/plain".into())],
            body: b"queued".to_vec(),
        };
        let _ = store.put(
            "idem:bench-hit",
            &stored,
            oxide_fw_dispatch::idem::IDEM_TTL_SECS,
        );
        b.iter(|| {
            let _ = store.get("idem:bench-hit");
        })
    });

    // The whole composition (the first execution's path): the stage's
    // get-miss → the buffered run → the put. `run` is the pipeline's
    // future, so the delta against `store_put` alone is the stage's
    // decision overhead.
    group.bench_function("around_dispatch_miss_run_store", |b| {
        let store = Arc::clone(&store);
        let rt = tokio::runtime::Runtime::new().expect("bench runtime");
        let mut n: u64 = 0;
        b.iter(|| {
            n += 1;
            let resp = resp.clone();
            let key = format!("bench-wire-{n}");
            rt.block_on(async {
                around_dispatch(store.as_ref(), &key, || {
                    let resp = resp.clone();
                    Box::pin(async move { resp })
                })
                .await;
            });
        })
    });

    group.finish();
}

criterion_group!(benches, bench_idem_wire);
criterion_main!(benches);
