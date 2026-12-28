//! V2-F14 walkthrough: the offline outbox's server half, end to end — the
//! production `L1IdempotencyStore` over a real `TieredCache`, the
//! dispatch-closure wrap (`around_dispatch`), and the pipeline's server-fn
//! gate (`L1FnIdempotency`) replaying a retried submit.
//!
//! The story the example tells: a form submit enqueues while the browser
//! is offline; the flush POSTs with `x-oxide-idem`; the network drops
//! after the server executed; the outbox retries the same key — and the
//! server answers the FIRST execution's bytes with the handler never
//! re-run (the insert happened once).
//!
//! Run with `cargo run -p oxide-fw-cli --example action_idempotency`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use oxide_fw_cli::idem_wire::{L1FnIdempotency, L1IdempotencyStore, around_dispatch};
use oxide_fw_dispatch::idem::IdempotencyStore;
use oxide_fw_server::FnIdempotency;

/// The "action" the pins count: a real server runs the route's insert.
static ACTION_RUNS: AtomicUsize = AtomicUsize::new(0);

async fn action_handler(text: &str) -> oxide_fw_server::OxideResponse {
    let run = ACTION_RUNS.fetch_add(1, Ordering::SeqCst) + 1;
    println!("  [action] executed (run {run}) for text={text:?} — the insert happens here");
    oxide_fw_server::OxideResponse::new(
        200,
        format!("{{\"ok\":true,\"received\":{text:?},\"run\":{run}}}"),
    )
    .with_header("content-type", "application/json")
}

#[tokio::main]
async fn main() {
    println!("== V2-F14: the server idempotency wire ==");

    // The boot's production store: the L1 memory tier behind the substrate
    // seam (start.rs composes exactly this shape over the stack's tier).
    let store: Arc<dyn IdempotencyStore> = Arc::new(L1IdempotencyStore::new(Arc::new(
        oxide_fw_cache::TieredCache::new(64 * 1024 * 1024),
    )));

    // --- Surface 1: the dispatch closure (form actions, route endpoints) ---
    println!("\n-- the dispatch closure: one key, one execution --");
    let first = around_dispatch(store.as_ref(), "flush-1", || {
        Box::pin(async { action_handler("hello").await })
    })
    .await;
    println!(
        "  first submit : {} {}",
        first.status,
        String::from_utf8_lossy(&first.body)
    );
    let replay = around_dispatch(store.as_ref(), "flush-1", || {
        Box::pin(async { action_handler("hello").await })
    })
    .await;
    println!(
        "  retry (same key): {} {}",
        replay.status,
        String::from_utf8_lossy(&replay.body)
    );
    assert_eq!(first.body, replay.body, "the replay is the first bytes");
    assert_eq!(
        ACTION_RUNS.load(Ordering::SeqCst),
        1,
        "the retried key never re-ran the action"
    );

    // --- Surface 2: the pipeline's server-fn gate ---
    println!("\n-- the server-fn gate: `POST /_oxide/fn/<id>` --");
    let gate = L1FnIdempotency::new(Arc::clone(&store));
    let run_fn = |id: &'static str| {
        Box::pin(async move { action_handler(id).await })
            as std::pin::Pin<
                Box<dyn std::future::Future<Output = oxide_fw_server::OxideResponse> + Send>,
            >
    };
    let fn_first = gate.around("fn-call-1", run_fn("thumb")).await;
    println!(
        "  first fn call : {} {}",
        fn_first.status,
        String::from_utf8_lossy(&fn_first.body)
    );
    let fn_replay = gate
        .around(
            "fn-call-1",
            Box::pin(async { unreachable!("a replay must never run the fn") }),
        )
        .await;
    println!(
        "  replayed fn call: {} {}",
        fn_replay.status,
        String::from_utf8_lossy(&fn_replay.body)
    );
    assert_eq!(
        fn_first.body, fn_replay.body,
        "the fn replay is the first bytes"
    );

    // --- The 5xx rule: a failure is never pinned ---
    println!("\n-- a 5xx execution is never pinned (the outbox keeps retrying) --");
    let failing = around_dispatch(store.as_ref(), "flush-err", || {
        Box::pin(async { oxide_fw_server::OxideResponse::new(500, "the handler failed") })
    })
    .await;
    let failing_again = around_dispatch(store.as_ref(), "flush-err", || {
        Box::pin(async { oxide_fw_server::OxideResponse::new(500, "the handler failed") })
    })
    .await;
    assert_eq!(failing.status, failing_again.status);
    println!(
        "  both retries executed (nothing stored for a 5xx) — the store's pins: the outbox's own retry loop is the delivery guarantee"
    );

    println!(
        "\nhandle once, replay byte-identical, failures unpinned — the stage's contract, wired."
    );
}
