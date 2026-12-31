//! The V2-F14 fn-arm pins: the `POST /_oxide/fn/<id>` arm composes the
//! request's `x-oxide-idem` through the pipeline's `FnIdempotency` gate —
//! the offline outbox's server half. Red-first per the house TDD rule:
//! the arm never consulted a gate before this milestone, so the replay
//! pin failed pre-impl (the fn re-ran on every retry).
//!
//! The gate's REAL decision core (the replay-identical-bytes /
//! store-2xx-4xx / DSP-116 contracts) is the dispatch crate's
//! `stage_idempotency`, pinned there and at the wire (`oxide-fw-cli`'s
//! idem pins); these pins prove the ARM composes it — the header is
//! resolved, the gate wraps the fn's execution, a gate-less or
//! header-less POST is the pre-F14 byte shape.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use oxide_fw_server::{FnIdempotency, OxideRequest, OxideResponse, Pipeline};

/// A counting server-fn dispatcher: the "fn ran" probe the pins diff
/// against (the encoded body folds the run index in, so a replay must
/// answer the first run's bytes).
struct CountingFns {
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl oxide_fw_server::ServerFnDispatcher for CountingFns {
    async fn dispatch(
        &self,
        id: &str,
        _args_json: &[u8],
    ) -> Result<Vec<u8>, oxide_fw_server::DispatchError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if id == "missing" {
            return Err(oxide_fw_server::DispatchError::not_found(id));
        }
        Ok(format!("{{\"run\":{n}}}").into_bytes())
    }
}

/// A gate that records the key it saw and answers a canned envelope
/// WITHOUT running the fn — the replay the pins assert the arm returns.
struct RecordingGate {
    keys: std::sync::Mutex<Vec<String>>,
    canned: OxideResponse,
}

#[async_trait::async_trait]
impl FnIdempotency for RecordingGate {
    async fn around(
        &self,
        idem: &str,
        run: std::pin::Pin<Box<dyn std::future::Future<Output = OxideResponse> + Send>>,
    ) -> OxideResponse {
        self.keys.lock().expect("gate keys").push(idem.to_string());
        drop(run); // the replay contract: the fn never runs
        self.canned.clone()
    }
}

fn fn_post(id: &str, idem: Option<&str>) -> OxideRequest {
    let mut headers = vec![(
        "content-type".to_string(),
        "application/oxide-fn".to_string(),
    )];
    if let Some(key) = idem {
        headers.push(("x-oxide-idem".to_string(), key.to_string()));
    }
    OxideRequest {
        method: "POST".into(),
        url: format!("/_oxide/fn/{id}"),
        headers: Arc::new(headers),
        header_index: std::sync::OnceLock::default(),
        body: "[]".into(),
        request_id: "fn-idem-pin".into(),
        trace: None,
        peer: None,
        rewrite_hops: 0,
        mw_resume_after: None,
    }
}

fn noop_dispatch() -> impl Fn(OxideRequest) -> futures::future::BoxFuture<'static, OxideResponse> {
    |_req| {
        Box::pin(async {
            OxideResponse::new(500, "the framework dispatch must not run for a fn POST")
        })
    }
}

/// The arm composes the gate: the header rides, the gate answers the
/// canned envelope, the fn never runs, the client sees the replay.
#[tokio::test]
async fn fn_arm_composes_the_gate_when_the_header_rides() {
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(RecordingGate {
        keys: std::sync::Mutex::new(Vec::new()),
        canned: OxideResponse::new(200, "{\"replayed\":true}")
            .with_header("content-type", "application/json"),
    });
    let p = Pipeline {
        server_fns: Some(Arc::new(CountingFns {
            calls: Arc::clone(&calls),
        })),
        fn_idempotency: Some(Arc::clone(&gate) as Arc<dyn FnIdempotency>),
        ..Pipeline::default()
    };
    let resp = p
        .serve_request(fn_post("thumb", Some("flush-1")), &noop_dispatch())
        .await;
    assert_eq!(resp.status, 200);
    assert!(
        String::from_utf8_lossy(&resp.body).contains("\"replayed\":true"),
        "the client saw the gate's replay, not a fresh envelope: {}",
        String::from_utf8_lossy(&resp.body)
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the gate's replay contract: the fn never ran"
    );
    assert_eq!(
        gate.keys.lock().expect("gate keys").as_slice(),
        ["flush-1"],
        "the arm resolved the header into the gate"
    );
}

/// The pass-through pin: no header (or no gate) is the pre-F14 shape —
/// the fn runs for every POST, byte-identical to the un-wired pipeline.
#[tokio::test]
async fn fn_arm_without_header_or_gate_runs_the_fn() {
    let calls = Arc::new(AtomicUsize::new(0));
    let gate_keys = std::sync::Arc::new(RecordingGate {
        keys: std::sync::Mutex::new(Vec::new()),
        canned: OxideResponse::new(200, "{}"),
    });
    // With a gate but without the header: the fn runs.
    let p = Pipeline {
        server_fns: Some(Arc::new(CountingFns {
            calls: Arc::clone(&calls),
        })),
        fn_idempotency: Some(Arc::clone(&gate_keys) as Arc<dyn FnIdempotency>),
        ..Pipeline::default()
    };
    let resp = p
        .serve_request(fn_post("thumb", None), &noop_dispatch())
        .await;
    assert_eq!(resp.status, 200);
    assert!(
        String::from_utf8_lossy(&resp.body).contains("\"run\":1"),
        "the headerless POST ran the fn: {}",
        String::from_utf8_lossy(&resp.body)
    );
    assert!(gate_keys.keys.lock().expect("keys").is_empty());

    // With the header but without a gate: the fn runs (the test helper's
    // posture — the pre-F14 byte shape).
    let calls_no_gate = Arc::new(AtomicUsize::new(0));
    let p_no_gate = Pipeline {
        server_fns: Some(Arc::new(CountingFns {
            calls: Arc::clone(&calls_no_gate),
        })),
        ..Pipeline::default()
    };
    let resp = p_no_gate
        .serve_request(fn_post("thumb", Some("flush-1")), &noop_dispatch())
        .await;
    assert_eq!(resp.status, 200);
    assert!(
        String::from_utf8_lossy(&resp.body).contains("\"run\":1"),
        "the gate-less POST ran the fn: {}",
        String::from_utf8_lossy(&resp.body)
    );
}
