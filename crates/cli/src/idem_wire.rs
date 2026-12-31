//! V2-F14: the server idempotency wire — the production halves the
//! substrate's `stage_idempotency` (`crates/dispatch/src/idem.rs`) waited
//! for. The substrate landed with its 12 pins and zero production call
//! sites: the outbox's `x-oxide-idem` retries reached a server that never
//! consulted a store, so the schema's "the server-side stage the outbox's
//! retries hit" claim was aspirational. This module is the wire.
//!
//! Three adapters compose the tested decision core into the live surfaces
//! the spec assigns (§V2-F14 "Server idempotency": POST actions and server
//! functions):
//!
//! - [`L1IdempotencyStore`] — the `IdempotencyStore` seam over the boot's
//!   L1 memory tier (`TieredCache::memory`, moka-sync). The spec's "look up
//!   `idem:<key>` in L1" rides the tier's own `Entry` shape: the 24 h TTL
//!   is the entry's policy, so an expired pin reads as a miss (the next
//!   replay re-executes, the honest degradation) and the tier's byte cap
//!   bounds the pins the memory tier holds.
//! - [`around_dispatch`] — the dispatch-closure half: one wrap around the
//!   whole POST execution (form actions and route endpoints) in the A04
//!   wrapper (`crates/cli/src/dispatch/entry.rs`), so a replay answers the
//!   first execution's final bytes — the re-rendered page, the redirect,
//!   the endpoint envelope — with the handler never re-invoked.
//! - [`L1FnIdempotency`] — the pipeline's `FnIdempotency` gate for the
//!   `POST /_oxide/fn/<id>` arm, composing `stage_idempotency` around the
//!   fn's envelope execution. The server crate stays substrate-agnostic
//!   (the F39 doctrine); the CLI, which depends on both crates, implements
//!   the gate over the same store.
//!
//! Currency rule: the idem currency is storable bytes, and a streamed body
//! is buffered by the wire — the `x-oxide-idem` header IS the caller's
//! opt-in to a replayable response, so the wire collects the stream once
//! and stores it (the outbox's urlencoded form POSTs are buffered anyway).
//! A stream that fails before it is fully collected answers the minted
//! [`IDEM_BODY`] error, nothing is stored, the next replay re-executes.

use oxide_fw_diagnostics::OxideError;
use oxide_fw_dispatch::idem::{
    ExecutedResponse, IdempotencyStore, IdempotencyVerdict, StoredResponse, stage_idempotency,
};

/// The minted code for a response body that could not be buffered into the
/// idempotency currency (a stream that failed mid-collection). Registered
/// in `docs/errors.toml`; loud, never a fabricated store row.
pub const IDEM_BODY: &str = "DSP-IDEM-BODY";

/// The header the offline outbox stamps on every queued replay (§V2-F14;
/// `packages/core/src/client/outbox.ts` sets it from the queue item's id).
pub const IDEM_HEADER: &str = "x-oxide-idem";

/// The current unix-millisecond instant (the cache tier's `stored_at`
/// convention).
fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(u64::MAX)
}

/// The production `IdempotencyStore`: the boot's L1 memory tier behind the
/// substrate's sync seam. `get`/`put` map `StoredResponse` onto the tier's
/// `Entry` (the 24 h TTL rides the policy, `stored_at` the wall clock), so
/// the stage's spec-verbatim contract executes against the same tier every
/// other L1 consumer reads.
pub struct L1IdempotencyStore {
    tier: std::sync::Arc<oxide_fw_cache::TieredCache>,
}

impl L1IdempotencyStore {
    /// Wrap the boot's typed tier. The stage keys `idem:<raw>` lookups
    /// ride the tier's memory half only (the spec's L1) — a restart drops
    /// the pins and the next replay re-executes, the honest degradation
    /// for a convenience seam.
    #[must_use]
    pub fn new(tier: std::sync::Arc<oxide_fw_cache::TieredCache>) -> Self {
        Self { tier }
    }
}

impl IdempotencyStore for L1IdempotencyStore {
    fn get(&self, key: &str) -> Result<Option<StoredResponse>, OxideError> {
        let Some(entry) = self.tier.memory.get(key) else {
            return Ok(None);
        };
        // Past the TTL the pin no longer speaks for the submission: a miss
        // (the tier's freshness window is the 24 h contract's teeth).
        if !entry.is_fresh(unix_ms()) {
            return Ok(None);
        }
        Ok(Some(StoredResponse {
            status: entry.status,
            headers: entry.headers.clone(),
            body: entry.body.clone(),
        }))
    }

    fn put(&self, key: &str, response: &StoredResponse, ttl_secs: u64) -> Result<(), OxideError> {
        let entry = oxide_fw_cache::Entry {
            body: response.body.clone(),
            status: response.status,
            headers: response.headers.clone(),
            tags: Vec::new(),
            policy: oxide_fw_cache::Policy {
                ttl: std::time::Duration::from_secs(ttl_secs),
                swr: None,
                stale_if_error: None,
                soft_tags: false,
            },
            stored_at: unix_ms(),
            etag: String::new(),
        };
        // The memory tier's insert is the admission rule itself: an entry
        // heavier than the tier's byte cap is refused silently (the moka
        // admission rule `insert` documents), which degrades to a pin the
        // next replay misses — the same honest posture as an expired pin,
        // never a request failure.
        self.tier.memory.insert(key, entry);
        Ok(())
    }
}

/// The wire's response mapping: the pipeline's response (buffered, or a
/// stream collected once) into the stage's currency. The `x-oxide-idem`
/// header is the caller's opt-in to a replayable response, so a streamed
/// body is buffered — the collect failure is the minted [`IDEM_BODY`],
/// nothing stored.
async fn executed_from_response(
    resp: oxide_fw_server::OxideResponse,
) -> Result<ExecutedResponse, OxideError> {
    use futures::StreamExt as _;
    let oxide_fw_server::OxideResponse {
        status,
        headers,
        body,
        stream,
    } = resp;
    let body = match stream {
        None => body.to_vec(),
        Some(mut stream) => {
            let mut collected = Vec::new();
            while let Some(item) = stream.next().await {
                match item {
                    Ok(chunk) => collected.extend_from_slice(&chunk),
                    Err(e) => {
                        return Err(OxideError::new(
                            IDEM_BODY,
                            format!("buffer the response body for the idempotency replay: {e}"),
                        ));
                    }
                }
            }
            collected
        }
    };
    Ok(ExecutedResponse {
        status,
        headers,
        body,
    })
}

/// The stored copy back into the pipeline's response shape (the replay
/// path): status and headers verbatim (the store already stripped
/// `set-cookie`), the first execution's bytes.
fn response_from_stored(stored: StoredResponse) -> oxide_fw_server::OxideResponse {
    let mut resp =
        oxide_fw_server::OxideResponse::new(stored.status, bytes::Bytes::from(stored.body));
    for (k, v) in stored.headers {
        resp = resp.with_header(&k, v);
    }
    resp
}

/// The stage's verdict back into the pipeline's response shape (the first
/// execution's path — the response rides verbatim, `set-cookie` included,
/// the stored copy is the stripped one).
fn response_from_executed(executed: ExecutedResponse) -> oxide_fw_server::OxideResponse {
    response_from_stored(oxide_fw_dispatch::idem::StoredResponse {
        status: executed.status,
        headers: executed.headers,
        body: executed.body,
    })
}

/// The dispatch-closure half of the wire: run one POST execution under the
/// stage's contract. A store hit replays the stored response (the handler
/// never runs); a miss executes and stores the 2xx/4xx outcome for 24 h; a
/// store failure warns `DSP-116` and the execution still answers (the
/// house loud-then-run convention). The A04 wrapper in
/// `crates/cli/src/dispatch/entry.rs` composes this around
/// `inner_dispatch` when the boot carries a store.
pub async fn around_dispatch(
    store: &dyn IdempotencyStore,
    idem: &str,
    run: impl FnOnce() -> std::pin::Pin<
        Box<dyn std::future::Future<Output = oxide_fw_server::OxideResponse> + Send>,
    >,
) -> oxide_fw_server::OxideResponse {
    match stage_idempotency(store, Some(idem), || async {
        executed_from_response(run().await).await
    })
    .await
    {
        Ok(IdempotencyVerdict::Replayed(stored)) => response_from_stored(stored),
        Ok(IdempotencyVerdict::Executed(executed)) => response_from_executed(executed),
        Err(e) => oxide_fw_server::OxideResponse::new(
            502,
            format!("the idempotency-path execution failed: {}", e.0.message),
        )
        .with_header("content-type", "text/plain; charset=utf-8"),
    }
}

/// The pipeline's server-fn gate: the same composition over the fn arm's
/// envelope execution (`run_server_fn`), so `POST /_oxide/fn/<id>` with
/// the outbox's header replays identically and the fn never re-runs. The
/// server crate names only this trait (the F39 doctrine); the boot attaches
/// [`L1FnIdempotency`] over the same store the closure half reads.
pub struct L1FnIdempotency {
    store: std::sync::Arc<dyn IdempotencyStore>,
}

impl L1FnIdempotency {
    /// Wrap the boot's idempotency store (the [`L1IdempotencyStore`] the
    /// closure half already composes — one store, two surfaces).
    #[must_use]
    pub fn new(store: std::sync::Arc<dyn IdempotencyStore>) -> Self {
        Self { store }
    }
}

#[async_trait::async_trait]
impl oxide_fw_server::FnIdempotency for L1FnIdempotency {
    async fn around(
        &self,
        idem: &str,
        run: std::pin::Pin<
            Box<dyn std::future::Future<Output = oxide_fw_server::OxideResponse> + Send>,
        >,
    ) -> oxide_fw_server::OxideResponse {
        around_dispatch(self.store.as_ref(), idem, || run).await
    }
}
