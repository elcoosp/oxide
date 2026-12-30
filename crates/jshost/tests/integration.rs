//! TDD suite for oxide-fw-jshost (spec §4, §4.2–§4.3, §4.5).
//!
//! Covers: framing (§4.2 "same op protocol"), least-loaded dispatch with
//! route-affinity (§4.3), the scripted test backend, the real `NodeHost` child
//! workers, the `V8Host` stub and the ops table (§4.5).

use bytes::Bytes;
use oxide_fw_jshost::*;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// `unwrap_err` needs the Ok type to be `Debug`; `CallStream`/`Arc<dyn Pool>` are not.
fn err_of<T>(r: Result<T>) -> oxide_fw_diagnostics::OxideError {
    match r {
        Ok(_) => panic!("expected an error"),
        Err(e) => e,
    }
}

fn entry(kind: &str) -> EntryRef {
    EntryRef {
        kind: kind.into(),
        module: "routes/index".into(),
        export: "default".into(),
    }
}

fn input(payload: serde_json::Value) -> CallInput {
    CallInput {
        payload,
        headers: std::collections::BTreeMap::default(),
        has_body: false,
        request_id: "req-1".into(),
        route: None,
    }
}

fn input_for(payload: serde_json::Value, request_id: &str) -> CallInput {
    CallInput {
        request_id: request_id.into(),
        ..input(payload)
    }
}

async fn wait_in_flight(pool: &dyn Pool, n: u64) {
    for _ in 0..100 {
        if pool.stats().in_flight == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("in_flight never reached {n}");
}

/// Poll until worker `idx` has reported its `Ready{pid}` greeting.
/// Generous budget (10 s): spawning `node` under full-workspace parallel
/// load can take a while; success returns on the first greeting.
async fn wait_ready(pool: &NodePool, idx: usize) -> Option<u32> {
    for _ in 0..200 {
        if let Some(pid) = pool.worker_pids()[idx] {
            return Some(pid);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

// ---------------------------------------------------------------- framing ---

#[test]
fn frame_unframe_roundtrip_over_all_message_kinds() {
    let msgs = vec![
        WorkerMsg::Ready { pid: 4242 },
        WorkerMsg::Call {
            id: 1,
            entry: entry("render"),
            input: input(json!({"title": "Hi"})),
        },
        WorkerMsg::CallOk {
            id: 2,
            chunks: vec!["aGk=".into(), "0JLQsA==".into()],
            complete: true,
        },
        WorkerMsg::CallChunk {
            id: 3,
            data_b64: "YWJj".into(),
        },
        WorkerMsg::CallChunkBin {
            id: 30,
            data: b"\x00\x01\x02raw bytes".to_vec(),
        },
        WorkerMsg::CallEnd { id: 4 },
        WorkerMsg::CallErr {
            id: 5,
            diagnostic: oxide_fw_diagnostics::Diagnostic::error("JSH-TEST", "boom")
                .with_fix("fix it"),
        },
        WorkerMsg::OpRequest {
            id: 6,
            op: Op::StreamWrite,
            args: json!({"n": 1}),
        },
        WorkerMsg::OpResponse {
            id: 7,
            ok: false,
            data: json!({"err": true}),
        },
        WorkerMsg::Pong { nonce: 9 },
    ];
    let mut buf: Vec<u8> = Vec::new();
    for m in &msgs {
        buf.extend_from_slice(&frame(m).unwrap());
    }
    let (out, consumed) = unframe(&buf).unwrap();
    assert_eq!(consumed, buf.len(), "all bytes consumed");
    assert_eq!(out.len(), msgs.len());
    for (got, want) in out.iter().zip(&msgs) {
        assert_eq!(
            serde_json::to_value(got).unwrap(),
            serde_json::to_value(want).unwrap(),
            "roundtrip mismatch for {want:?}"
        );
    }
}

#[test]
fn unframe_empty_partial_and_multiple_frames() {
    // empty buffer
    let (msgs, consumed) = unframe(&[]).unwrap();
    assert!(msgs.is_empty() && consumed == 0);
    let f = frame(&WorkerMsg::Pong { nonce: 1 }).unwrap();
    // partial: truncated length prefix
    let (msgs, consumed) = unframe(&f[..3]).unwrap();
    assert!(msgs.is_empty() && consumed == 0);
    // partial: complete length prefix but truncated body
    let (msgs, consumed) = unframe(&f[..f.len() - 1]).unwrap();
    assert!(msgs.is_empty() && consumed == 0);
    // two complete frames followed by a partial third
    let mut buf = Vec::new();
    buf.extend_from_slice(&f);
    buf.extend_from_slice(&f);
    buf.extend_from_slice(&f[..2]);
    let (msgs, consumed) = unframe(&buf).unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(consumed, f.len() * 2, "only complete frames are consumed");
}

#[test]
fn unframe_protocol_errors() {
    // declared length beyond the 64 MiB guard → JSH-FRAME
    let mut buf = (70u32 * 1024 * 1024).to_le_bytes().to_vec();
    buf.extend_from_slice(b"{}");
    assert_eq!(unframe(&buf).unwrap_err().0.code, "JSH-FRAME");

    // complete frame (kind 0) whose payload is not protocol JSON → JSH-JSON
    let payload = b"not json at all";
    let mut buf2 = u32::try_from(payload.len() + 1)
        .unwrap()
        .to_le_bytes()
        .to_vec();
    buf2.push(0); // kind byte
    buf2.extend_from_slice(payload);
    let e = unframe(&buf2).unwrap_err();
    assert_eq!(e.0.code, "JSH-JSON");
    assert!(e.0.message.contains("not valid protocol JSON"));

    // unknown kind → JSH-FRAME
    let mut buf3 = 2u32.to_le_bytes().to_vec();
    buf3.push(9); // unknown kind
    buf3.push(0);
    assert_eq!(unframe(&buf3).unwrap_err().0.code, "JSH-FRAME");

    // a binary chunk frame round-trips (kind 1).
    let mut buf4 = 9u32.to_le_bytes().to_vec(); // len = kind(1) + id(8)
    buf4.push(1);
    buf4.extend_from_slice(&7u64.to_le_bytes());
    let (msgs, _) = unframe(&buf4).unwrap();
    assert!(matches!(msgs[0], WorkerMsg::CallChunkBin { id: 7, ref data } if data.is_empty()));
}

// ------------------------------------------------------------- dispatch -----

#[test]
fn choose_worker_table() {
    let cases: &[(&[u64], Option<usize>, usize, &str)] = &[
        (&[], None, 0, "empty loads → 0"),
        (&[0], None, 0, "single worker"),
        (&[3, 1, 2], None, 1, "min load wins"),
        (&[2, 2, 1, 2], None, 2, "unique min found"),
        (&[1, 1, 1], None, 0, "tie → lowest index"),
        (&[1, 1], Some(1), 1, "affinity preferred at equal load"),
        (&[4, 5], Some(1), 1, "affinity preferred within min+1"),
        (&[5, 9], Some(1), 0, "affinity beyond min+1 ignored"),
        (&[5, 9], Some(7), 0, "out-of-bounds affinity ignored"),
        (&[0, 3, 7], Some(2), 0, "affinity too loaded → min index"),
    ];
    for (loads, affinity, want, why) in cases {
        assert_eq!(choose_worker(loads, *affinity), *want, "case: {why}");
    }
}

// ---------------------------------------------------------------- ops -------

#[test]
fn ops_table_roundtrip_and_names() {
    for v in 1u16..=11 {
        let op = Op::from_u16(v).unwrap_or_else(|| panic!("op {v} must exist"));
        assert_eq!(op as u16, v);
        assert_eq!(Op::from_u16(op as u16), Some(op));
        assert_ne!(op_name(op), "");
    }
    assert_eq!(Op::from_u16(0), None);
    // `CompileModule = 12` was added for the loader-path compilation
    // (§9.3 / §6.2); 13 is the first unused value.
    assert_eq!(Op::from_u16(12), Some(Op::CompileModule));
    assert_eq!(Op::from_u16(13), None);
    assert_eq!(Op::from_u16(u16::MAX), None);
    assert_eq!(op_name(Op::StreamWrite), "stream_write");
    assert_eq!(op_name(Op::RequestBodyRead), "request_body_read");
    assert_eq!(op_name(Op::Trace), "trace");
    assert_eq!(op_name(Op::CompileModule), "compile_module");
}

// -------------------------------------------------------- scripted backend ---

#[tokio::test]
async fn scripted_host_complete_stream_and_stats() {
    let host = ScriptedHost::with_handler(Arc::new(|entry, input| {
        assert_eq!(entry.kind, "render");
        assert_eq!(input.request_id, "req-1");
        Ok(CallStream::Complete(Bytes::from_static(b"<html>ok</html>")))
    }));
    let pool = host
        .render_pool(PoolConfig {
            size: 2,
            ..Default::default()
        })
        .unwrap();
    let mut s = pool.call(entry("render"), input(json!({}))).await.unwrap();
    assert_eq!(
        s.collect().await.unwrap().as_ref(),
        b"<html>ok</html>".as_slice()
    );
    let st = pool.stats();
    assert_eq!(st.workers, 2);
    assert_eq!(st.completed, 1);
    assert_eq!(st.failed, 0);
    // tooling_pool is backed by the same handler
    let tpool = host.tooling_pool(PoolConfig::default()).unwrap();
    assert_eq!(tpool.stats().workers, PoolConfig::default().size);
}

#[tokio::test]
async fn scripted_host_chunked_stream_and_failed_counter() {
    let host = ScriptedHost::with_handler(Arc::new(|_entry, _input| {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            for part in ["<html>", "chunked", "</html>"] {
                tx.send(Ok(Bytes::from(part.to_string()))).await.unwrap();
            }
        });
        Ok(CallStream::Chunked(rx))
    }));
    let pool = host.tooling_pool(PoolConfig::default()).unwrap();
    let mut s = pool
        .call(entry("tooling:compile"), input(json!({})))
        .await
        .unwrap();
    assert_eq!(
        s.collect().await.unwrap().as_ref(),
        b"<html>chunked</html>".as_slice()
    );
    assert_eq!(pool.stats().completed, 1);

    let failing = ScriptedHost::with_handler(Arc::new(|_e, _i| {
        Err(err("JSH-SCRIPT", "handler rejected"))
    }));
    let fp = failing.render_pool(PoolConfig::default()).unwrap();
    let e = err_of(fp.call(entry("render"), input(json!({}))).await);
    assert_eq!(e.0.code, "JSH-SCRIPT");
    let st = fp.stats();
    assert_eq!(st.failed, 1);
    assert_eq!(st.completed, 0);
}

#[tokio::test]
async fn scripted_default_host_returns_noscript() {
    let pool = ScriptedHost::default()
        .render_pool(PoolConfig::default())
        .unwrap();
    let e = err_of(pool.call(entry("render"), input(json!({}))).await);
    assert_eq!(e.0.code, "JSH-NOSCRIPT");
    assert!(e.0.message.contains("with_handler"));
    let st = pool.stats();
    assert_eq!(st.failed, 1);
    assert_eq!(st.completed, 0);
    assert_eq!(ScriptedHost::default().backend_name(), "scripted");
}

// ------------------------------------------------------------ Node backend ---

fn node_cfg(size: usize) -> PoolConfig {
    PoolConfig {
        size,
        recycle_after_requests: 1_000,
        ..Default::default()
    }
}

#[tokio::test]
async fn node_host_tooling_compile_echo() {
    let host = NodeHost::new(NodeHost::worker_script_default());
    let pool = host.tooling_pool(node_cfg(1)).unwrap();
    let mut s = pool
        .call(
            entry("tooling:compile"),
            input(json!({"code": "export const a = 1"})),
        )
        .await
        .unwrap();
    let body = s.collect().await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["code"], "EXPORT CONST A = 1");
    let st = pool.stats();
    assert_eq!(st.completed, 1);
    assert_eq!(st.failed, 0);
    assert!(st.queue_wait_ms_p50 >= 0.0 && st.queue_wait_ms_p99 >= st.queue_wait_ms_p50);
}

#[tokio::test]
async fn node_host_render_complete_and_chunked() {
    let host = NodeHost::new(NodeHost::worker_script_default());
    let pool = host.render_pool(node_cfg(2)).unwrap();
    // complete path (single CallOk with base64 data)
    let mut s = pool
        .call(entry("render"), input(json!({"title": "Hi"})))
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&s.collect().await.unwrap()).unwrap();
    assert_eq!(v["html"], "<html>Hi</html>");
    // chunked path (CallChunk* + CallEnd)
    let mut s2 = pool
        .call(entry("render"), input(json!({"chunked": true})))
        .await
        .unwrap();
    assert_eq!(
        s2.collect().await.unwrap().as_ref(),
        b"<html>render</html>".as_slice()
    );
    assert_eq!(pool.stats().completed, 2);
    assert_eq!(pool.stats().workers, 2);
}

#[tokio::test]
async fn node_host_call_err_path_and_recovery() {
    let host = NodeHost::new(NodeHost::worker_script_default());
    let pool = host.render_pool(node_cfg(1)).unwrap();
    let e = err_of(pool.call(entry("boom"), input(json!({}))).await);
    assert_eq!(e.0.code, "JSH-BOOM");
    assert_eq!(pool.stats().failed, 1);
    // the worker survives an application-level error; next call succeeds
    let mut s = pool
        .call(entry("render"), input(json!({"title": "after"})))
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&s.collect().await.unwrap()).unwrap();
    assert_eq!(v["html"], "<html>after</html>");
}

#[tokio::test]
async fn node_host_worker_crash_fails_in_flight_and_respawns() {
    let pool = NodePool::spawn("node", NodeHost::worker_script_default(), node_cfg(1)).unwrap();
    // "die" makes the worker exit without replying → JSH-CRASH for the in-flight call
    let e = err_of(pool.call(entry("die"), input(json!({}))).await);
    assert_eq!(e.0.code, "JSH-CRASH");
    let st = pool.stats();
    assert_eq!(st.crashed, 1);
    assert_eq!(st.failed, 1);
    // §4.3 failure isolation: the supervisor replaces the dead worker
    let mut s = pool
        .call(entry("render"), input(json!({"title": "back"})))
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&s.collect().await.unwrap()).unwrap();
    assert_eq!(v["html"], "<html>back</html>");
}

#[tokio::test]
async fn node_host_recycles_worker_after_request_threshold() {
    let pool = NodePool::spawn(
        "node",
        NodeHost::worker_script_default(),
        PoolConfig {
            recycle_after_requests: 2,
            ..node_cfg(1)
        },
    )
    .unwrap();
    let pid1 = wait_ready(&pool, 0).await;
    assert!(pid1.is_some(), "worker sent Ready{{pid}}");
    for _ in 0..2 {
        pool.call(entry("tooling:compile"), input(json!({"code": "x"})))
            .await
            .unwrap();
    }
    assert_eq!(
        pool.stats().recycles,
        0,
        "no recycle before the threshold is crossed"
    );
    // the 3rd dispatch crosses recycle_after_requests=2 → kill+respawn
    pool.call(entry("tooling:compile"), input(json!({"code": "y"})))
        .await
        .unwrap();
    assert_eq!(pool.stats().recycles, 1);
    assert_eq!(pool.stats().completed, 3);
    let pid2 = wait_ready(&pool, 0).await;
    assert!(pid2.is_some(), "replacement worker sent Ready{{pid}}");
    assert_ne!(pid2, pid1, "worker process was replaced");
}

#[tokio::test]
async fn node_host_abort_request_then_drain() {
    let pool = NodePool::spawn("node", NodeHost::worker_script_default(), node_cfg(1)).unwrap();

    // abort: pending call for request "req-abort" resolves JSH-ABORT (§9.6)
    let p1 = Arc::clone(&pool);
    let h = tokio::spawn(async move {
        p1.call(entry("sleep"), input_for(json!({"ms": 400}), "req-abort"))
            .await
    });
    wait_in_flight(&*pool, 1).await;
    pool.abort_request("req-abort");
    let e = err_of(h.await.unwrap());
    assert_eq!(e.0.code, "JSH-ABORT");
    assert_eq!(pool.stats().failed, 1);
    // aborting an unknown request id is a no-op
    pool.abort_request("req-never-seen");

    // drain: in-flight completes, new calls are rejected (§12.2)
    let p2 = Arc::clone(&pool);
    let h2 = tokio::spawn(async move {
        p2.call(entry("sleep"), input_for(json!({"ms": 150}), "req-drain"))
            .await
    });
    wait_in_flight(&*pool, 1).await;
    pool.drain().await;
    assert!(
        h2.await.unwrap().is_ok(),
        "drain waits for the in-flight call"
    );
    let e2 = err_of(pool.call(entry("render"), input(json!({}))).await);
    assert_eq!(e2.0.code, "JSH-DRAIN");
}

#[test]
fn node_host_missing_node_binary_or_script_fails_fast() {
    let host = NodeHost::new(NodeHost::worker_script_default());
    let mut bad_bin = NodeHost::new(NodeHost::worker_script_default());
    bad_bin.node_bin = "/nonexistent/oxide-no-node".into();
    let e = err_of(bad_bin.render_pool(PoolConfig::default()));
    assert_eq!(e.0.code, "JSH-NODE");
    let e2 = err_of(bad_bin.tooling_pool(PoolConfig::default()));
    assert_eq!(e2.0.code, "JSH-NODE");
    // node exists but the worker script does not
    let bad_script = NodeHost::new("/definitely/not/oxide-worker.mjs");
    let e3 = err_of(bad_script.render_pool(PoolConfig::default()));
    assert_eq!(e3.0.code, "JSH-NODE");
    let _ = host; // the default host is only usable when `node` is installed
}

// ------------------------------------------------------------- V8 backend ---

#[cfg(feature = "v8")]
fn v8_cfg(size: usize) -> PoolConfig {
    PoolConfig {
        size,
        ..Default::default()
    }
}

/// Write a one-file ESM module into `dir` and return its absolute path. The
/// V8 host loads modules from disk through `FsModuleLoader`, so each test
/// gets a real file rather than the old hardcoded `routes/index`.
#[cfg(feature = "v8")]
fn v8_module(dir: &std::path::Path, name: &str, source: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, source).unwrap();
    p.to_string_lossy().to_string()
}

/// An `EntryRef` pointing at a real module file.
#[cfg(feature = "v8")]
fn v8_entry(module: &str, export: &str) -> EntryRef {
    EntryRef {
        kind: "render".into(),
        module: module.into(),
        export: export.into(),
    }
}

#[tokio::test]
#[cfg(feature = "v8")]
async fn v8_host_runs_a_module_export() {
    let dir = tempfile::tempdir().unwrap();
    let module = v8_module(
        dir.path(),
        "mod.mjs",
        "export function echo(p) { return { html: '<html>' + p.title + '</html>' }; }\n",
    );

    let host = V8Host::new();
    assert_eq!(host.backend_name(), "v8");
    let pool = host.render_pool(v8_cfg(1)).unwrap();
    let mut s = pool
        .call(v8_entry(&module, "echo"), input(json!({"title": "Hi"})))
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&s.collect().await.unwrap()).unwrap();
    assert_eq!(v["html"], "<html>Hi</html>");

    let st = pool.stats();
    assert_eq!(st.completed, 1);
    assert_eq!(st.failed, 0);
    assert_eq!(st.workers, 1);
}

#[tokio::test]
#[cfg(feature = "v8")]
async fn v8_plugin_ops_load_once_and_call_hooks_positionally() {
    let dir = tempfile::tempdir().unwrap();
    let module = v8_module(
        dir.path(),
        "plugin.mjs",
        "export default {\n           name: 'demo',\n           transform(code, id) { return code.replace('__ID__', id); },\n           routes() { return { entries: [] }; },\n         };\n",
    );
    let host = V8Host::new();
    // One worker so the plugin cache populated by plugin:load is visible to
    // the plugin:call below.
    let pool = host.tooling_pool(v8_cfg(1)).unwrap();

    let mut s = pool
        .call(
            EntryRef {
                kind: "plugin:load".into(),
                module: module.clone(),
                export: "default".into(),
            },
            input(json!({ "path": module })),
        )
        .await
        .expect("plugin:load");
    let loaded: serde_json::Value = serde_json::from_slice(&s.collect().await.unwrap()).unwrap();
    assert_eq!(
        loaded["name"], "demo",
        "plugin default export loaded: {loaded}"
    );
    assert!(
        loaded["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h == "transform")
    );

    let mut s = pool
        .call(
            EntryRef {
                kind: "plugin:call".into(),
                module: module.clone(),
                export: "transform".into(),
            },
            input(json!({
                "path": module,
                "hook": "transform",
                "args": { "code": "source __ID__", "id": "src/a.ts" }
            })),
        )
        .await
        .expect("plugin:call");
    let out: serde_json::Value = serde_json::from_slice(&s.collect().await.unwrap()).unwrap();
    assert_eq!(out, "source src/a.ts", "positional (code, id) order");

    let mut s = pool
        .call(
            EntryRef {
                kind: "plugin:call".into(),
                module: module.clone(),
                export: "routes".into(),
            },
            input(json!({
                "path": module,
                "hook": "routes",
                "args": { "root": "/tmp/project" }
            })),
        )
        .await
        .expect("plugin:call routes");
    let routes: serde_json::Value = serde_json::from_slice(&s.collect().await.unwrap()).unwrap();
    assert_eq!(
        routes["entries"],
        json!([]),
        "single-argument hook fallback"
    );
}

#[tokio::test]
#[cfg(feature = "v8")]
async fn v8_host_boom_and_missing_module_report_errors() {
    let host = V8Host::new();
    let pool = host.tooling_pool(v8_cfg(1)).unwrap();

    // `boom` is a Rust-side sentinel the pool mirrors from the Node worker.
    let e = err_of(pool.call(entry("boom"), input(json!({}))).await);
    assert_eq!(e.0.code, "JSH-BOOM");

    // An entry with no module cannot be dispatched.
    let e2 = err_of(
        pool.call(
            EntryRef {
                kind: "render".into(),
                module: String::new(),
                export: "x".into(),
            },
            input(json!({})),
        )
        .await,
    );
    assert_eq!(e2.0.code, "JSH-V8");

    let st = pool.stats();
    assert_eq!(st.failed, 2);
    assert_eq!(st.completed, 0);
}

#[tokio::test]
#[cfg(feature = "v8")]
async fn v8_host_multiple_workers_dispatch_and_drain() {
    let dir = tempfile::tempdir().unwrap();
    let module = v8_module(
        dir.path(),
        "mod.mjs",
        "export function echo(p) { return { html: '<html>' + p.title + '</html>' }; }\n",
    );

    let host = V8Host::new();
    let pool = host.render_pool(v8_cfg(2)).unwrap();
    assert_eq!(pool.stats().workers, 2);

    let mut a = pool
        .call(v8_entry(&module, "echo"), input(json!({"title": "A"})))
        .await
        .unwrap();
    let mut b = pool
        .call(v8_entry(&module, "echo"), input(json!({"title": "B"})))
        .await
        .unwrap();
    let va: serde_json::Value = serde_json::from_slice(&a.collect().await.unwrap()).unwrap();
    let vb: serde_json::Value = serde_json::from_slice(&b.collect().await.unwrap()).unwrap();
    assert!(va["html"] == "<html>A</html>" || va["html"] == "<html>B</html>");
    assert!(vb["html"] == "<html>A</html>" || vb["html"] == "<html>B</html>");

    // Drain: rejects new calls (§12.2).
    pool.drain().await;
    let e = err_of(pool.call(v8_entry(&module, "echo"), input(json!({}))).await);
    assert_eq!(e.0.code, "JSH-DRAIN");
}

#[tokio::test]
#[cfg(feature = "v8")]
async fn v8_host_abort_request_resolves_pending_call() {
    let dir = tempfile::tempdir().unwrap();
    let module = v8_module(
        dir.path(),
        "mod.mjs",
        "export function echo(p) { return { html: '<html>' + p.title + '</html>' }; }\n",
    );

    let host = V8Host::new();
    let pool = host.render_pool(v8_cfg(1)).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    pool.abort_request("req-not-in-flight"); // no-op on unknown id
    let mut s = pool
        .call(
            v8_entry(&module, "echo"),
            input(json!({"title": "post-abort"})),
        )
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&s.collect().await.unwrap()).unwrap();
    assert_eq!(v["html"], "<html>post-abort</html>");
}

#[tokio::test]
#[cfg(feature = "v8")]
async fn v8_pool_recycles_warm() {
    // §4.3 lifecycle: a worker is replaced after `recycle_after_requests`
    // successful calls. The replacement is warm — a fresh worker is spawned
    // before the old one is signalled to exit.
    let dir = tempfile::tempdir().unwrap();
    let module = v8_module(
        dir.path(),
        "mod.mjs",
        "export function echo() { return { ok: true }; }\n",
    );

    let host = V8Host::new();
    let cfg = PoolConfig {
        size: 1,
        recycle_after_requests: 2,
        ..Default::default()
    };
    let pool = host.render_pool(cfg).unwrap();
    assert_eq!(pool.stats().recycles, 0);

    for _ in 0..2 {
        let mut s = pool
            .call(v8_entry(&module, "echo"), input(json!({})))
            .await
            .unwrap();
        let _ = s.collect().await.unwrap();
    }

    // Warm replacement is async: wait for the recycle to land BEFORE the
    // next call, otherwise the call races the replacement spawn and
    // honestly fails JSH-POOL (no live worker yet) — that race is by
    // design (BUG-03), not what this test asserts.
    for _ in 0..200 {
        if pool.stats().recycles >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        pool.stats().recycles >= 1,
        "expected a recycle after 2 calls"
    );

    let mut s = pool
        .call(v8_entry(&module, "echo"), input(json!({})))
        .await
        .unwrap();
    let _ = s.collect().await.unwrap();

    let st = pool.stats();
    assert!(
        st.recycles >= 1,
        "expected at least one recycle, got {}",
        st.recycles
    );
    assert_eq!(st.failed, 0, "recycle must not fail any call");
    assert_eq!(st.completed, 3);
}

// ------------------------------------------------------- §4.5 V8 ops

/// The op namespace is exposed on `globalThis.oxide` and dispatches to the
/// Rust op functions. A module calls `oxide.trace` and returns the value, so
/// the round-trip through a real op is asserted.
#[tokio::test]
#[cfg(feature = "v8")]
async fn v8_ops_are_registered_and_callable() {
    let dir = tempfile::tempdir().unwrap();
    let module = v8_module(
        dir.path(),
        "ops.mjs",
        "export function probe() {\n           const id = globalThis.oxide.trace('hello');\n           return { id };\n         }\n",
    );

    let host = V8Host::new();
    let pool = host
        .render_pool(PoolConfig {
            size: 1,
            ..Default::default()
        })
        .unwrap();
    let mut s = pool
        .call(v8_entry(&module, "probe"), input(json!({})))
        .await
        .unwrap();
    let body = s.collect().await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // `op_oxide_trace` returns `trace-<16 hex>` for a deterministic name.
    let id = v["id"].as_str().expect("id string");
    assert!(id.starts_with("trace-"), "got {id}");
    assert_eq!(id.len(), "trace-".len() + 16, "got {id}");
}

#[test]
#[cfg(feature = "v8")]
fn op_decls_returns_the_documented_ops() {
    // The V8 op surface (§4.5/§4.6): log, trace, serialize, random, sleep.
    // `random` and `sleep` back `crypto.getRandomValues` and the timer shims
    // the §4.6 tier-1 prelude installs, so they live in the ops table rather
    // than in the JS bootstrap.
    let decls = oxide_fw_jshost::v8_ops::op_decls();
    assert_eq!(
        decls.len(),
        14,
        "expected log/trace/serialize/random/sleep + 3 cache ops + fetch + stream_write + compile_module + loader_emit + the F19 env/fs boundary ops"
    );
    // Op names are namespaced with the `op_oxide_` prefix so the JS side can
    // distinguish them from deno_core built-ins.
    let names: Vec<&str> = decls.iter().map(|d| d.name).collect();
    for want in [
        "op_oxide_log",
        "op_oxide_trace",
        "op_oxide_serialize",
        "op_oxide_random",
        "op_oxide_sleep",
        "op_oxide_cache_get",
        "op_oxide_cache_set",
        "op_oxide_cache_tag",
        "op_oxide_fetch",
        "op_oxide_stream_write",
    ] {
        assert!(
            names.iter().any(|n| n.contains(want)),
            "missing {want}: {names:?}"
        );
    }
}

// ------------------------------ §4.3 / P0-2(b): mid-stream crash

/// A worker that emits one chunk then exits mid-stream must produce a
/// `JSH-CRASH` from `CallStream::collect()`, not a clean partial.
///
/// Before the fix, `fail_all` cleared the `streams` map — dropping every
/// `Sender` — so a `CallStream::Chunked` receiver saw `recv() == None` and
/// `collect()` returned `Ok(partial)`. A user got a 200 with a silently
/// truncated body. The fix sends `Err(JSH-CRASH)` to each open stream
/// before dropping the sender.
#[tokio::test]
async fn chunked_stream_fails_on_worker_crash_not_silent_partial() {
    let pool = NodePool::spawn("node", NodeHost::worker_script_default(), node_cfg(1)).unwrap();

    // The worker sends one chunk (`partial`), sleeps 20 ms so the host
    // observes it and builds `CallStream::Chunked`, then exits.
    let mut s = pool
        .call(entry("stream-die"), input(json!({})))
        .await
        .unwrap();

    // `collect()` must surface the crash, not silently return the partial
    // bytes as a success.
    let e = s
        .collect()
        .await
        .expect_err("mid-stream crash must error, not return a truncated Ok");
    assert_eq!(
        e.0.code, "JSH-CRASH",
        "mid-stream crash code; message: {}",
        e.0.message
    );

    // The crashed counter advanced — same accounting as a mid-call crash.
    let st = pool.stats();
    assert!(st.crashed >= 1, "crashed counter: {st:?}");
}

// ------------------------------ §17.2: --offline-plugins (contract)

/// §17.2: `PoolConfig::offline_plugins = true` must reach the worker child
/// as `OXIDE_OFFLINE_PLUGINS=1`. That env var is the contract the real
/// worker's fetch shim reads; a worker that consumes the contract and
/// refuses fetch on it is what makes the spec's deny real. This test
/// exercises both the wiring and the deny through a self-contained probe
/// worker (a test-only fixture in this directory).
#[tokio::test]
async fn offline_plugins_env_reaches_the_worker_and_denies_fetch() {
    use std::path::PathBuf;

    let worker = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("worker")
        .join("offline_probe_worker.mjs");
    assert!(
        worker.is_file(),
        "probe worker present: {}",
        worker.display()
    );

    let mut cfg = PoolConfig {
        size: 1,
        recycle_after_requests: 1_000,
        ..Default::default()
    };
    // Explicit set — do NOT rely on the process env (the other tests share
    // this process; env is process-global; this test owns its own state).
    cfg.offline_plugins = true;

    let pool = NodePool::spawn("node", worker, cfg).unwrap();
    let mut s = pool
        .call(entry("fetch:probe"), input(json!({})))
        .await
        .expect("probe call");
    let out = s.collect().await.expect("collect");
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();

    // (1) wiring: the child sees the env var the Rust side set.
    assert_eq!(
        v["offline_env"].as_str(),
        Some("1"),
        "PoolConfig::offline_plugins must reach the child env: {v}"
    );
    // (2) deny: under the flag, a fetch attempt refuses before egress.
    assert_eq!(
        v["fetch"]["error_code"].as_str(),
        Some("JSH-OFFLINE"),
        "offline-plugins must deny fetch with JSH-OFFLINE: {v}"
    );
}

/// §17.2: the negative half — with `offline_plugins = false`, the child
/// sees `OXIDE_OFFLINE_PLUGINS=0` and the gate is open (a fetch to a
/// closed port fails for a network reason, not `JSH-OFFLINE`). Without
/// this test, the positive test could pass even if the child was always
/// offline, or if the flag never toggled.
#[tokio::test]
async fn offline_plugins_disabled_leaves_fetch_gate_open() {
    use std::path::PathBuf;

    let worker = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("worker")
        .join("offline_probe_worker.mjs");

    let mut cfg = PoolConfig {
        size: 1,
        recycle_after_requests: 1_000,
        ..Default::default()
    };
    cfg.offline_plugins = false;

    let pool = NodePool::spawn("node", worker, cfg).unwrap();
    let mut s = pool
        .call(entry("fetch:probe"), input(json!({})))
        .await
        .expect("probe call");
    let out = s.collect().await.expect("collect");
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();

    assert_eq!(
        v["offline_env"].as_str(),
        Some("0"),
        "offline disabled → env reports '0': {v}"
    );
    assert_ne!(
        v["fetch"]["error_code"].as_str(),
        Some("JSH-OFFLINE"),
        "gate is open when offline_plugins=false: {v}"
    );
}

// --------------------- concurrent cold middleware (50-way storm) ----------

/// Regression: N concurrent cold `middleware:run` calls for the same module
/// must share ONE compile+write. Simultaneous cold requests used to each
/// rewrite the process-shared `.oxide/transform/<hash>.ts` scratch file,
/// so a concurrent `import()` could read a partially written module and the
/// middleware stage answered 500 (the CI `/` benchmark's 1149/5000 500s).
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_cold_middleware_calls_compile_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting(AtomicUsize);
    #[async_trait::async_trait]
    impl TransformHandler for Counting {
        async fn transform(&self, _id: &str, source: &str) -> Result<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(source.to_string())
        }
    }

    let count = Arc::new(Counting(AtomicUsize::new(0)));
    let node_pool =
        NodePool::spawn("node", NodeHost::worker_script_default(), node_cfg(1)).unwrap();
    let handler: Arc<dyn TransformHandler> = Arc::clone(&count) as Arc<dyn TransformHandler>;
    node_pool.with_transform_handler(&handler);
    assert!(
        wait_ready(&node_pool, 0).await.is_some(),
        "the node worker reports ready"
    );
    let pool: Arc<dyn Pool> = Arc::new(node_pool);

    let dir = tempfile::tempdir().unwrap();
    let mw = dir.path().join("middleware.ts");
    std::fs::write(
        &mw,
        "export function middleware(request: Request, ctx: { locals: Record<string, unknown> }) {\n  return { locals: { ...ctx.locals, path: new URL(request.url).pathname } }\n}\n",
    )
    .unwrap();

    let host = Arc::new(MiddlewareHost::new(Arc::clone(&pool)));
    let mut set = Vec::new();
    for _ in 0..20 {
        let host = Arc::clone(&host);
        let module_path = mw.to_str().unwrap().to_string();
        set.push(tokio::spawn(async move {
            let params = serde_json::Map::new();
            let headers: Vec<(String, String)> = Vec::new();
            let body: Vec<u8> = Vec::new();
            host.run(oxide_fw_jshost::loader_host::EndpointRunArgs {
                module_path: &module_path,
                method: "GET",
                url: "http://localhost/",
                params: &params,
                headers: &headers,
                body: &body,
                locals: None,
            })
            .await
        }));
    }
    for (i, h) in set.into_iter().enumerate() {
        let out = h
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("call {i} failed: {} {}", e.0.code, e.0.message));
        assert_eq!(out.status, 200, "call {i}");
    }
    assert_eq!(
        count.0.load(Ordering::SeqCst),
        1,
        "concurrent cold middleware calls share one compile_module"
    );
}
