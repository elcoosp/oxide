//! Framework adapter host (spec §7, §6.3).
//!
//! Loads a user's oxide.config.ts through the JS worker, extracts the
//! `FrameworkAdapter` the config exports (the value passed to
//! `defineConfig({ framework: ... })`), and dispatches `render()` calls
//! through the same worker. This is the Rust side of the JS↔Rust contract
//! documented in `packages/core/src/server/README.md`.
//!
//! Two ops, both routed through a `Pool` (spec §4.2):
//!
//! | op                 | payload                 | response                                  |
//! |--------------------|-------------------------|-------------------------------------------|
//! | `framework:load`   | `{ path }`              | `{ name, extensions, capabilities }`      |
//! | `framework:render` | `{ path, input }`       | `{ html }`                                |
//!
//! The worker dynamic-imports the config file (`.ts` or `.mjs`), evaluates
//! the module, and either returns a §7 descriptor (load) or calls
//! `adapter.render(input)` and drains the returned `ReadableStream<Uint8Array>`
//! into one HTML string (render). This is deliberately the "collect the
//! whole stream" path — chunked streaming through the worker is a follow-up.
//!
//! Errors surface as `JSH-FRAMEWORK` diagnostics with the worker's message
//! attached. Any adapter-side throw (a page component that panics, a missing
//! framework dep, invalid JSON in the response) becomes a `JSH-FRAMEWORK`
//! error the caller can render as an error boundary (§10.2 step 5).

use crate::framework_renderer::{FrameworkPipelineRender, RenderStream};
use crate::{CallInput, CallStream, EntryRef, Pool, Result};
use bytes::Bytes;
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// Descriptor for a loaded `FrameworkAdapter` — the subset of §7 the Rust
/// pipeline needs before it dispatches a render call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FrameworkDescriptor {
    /// Adapter name (`react` / `vue` / `svelte` / `solid`).
    pub name: String,
    /// File extensions the adapter claims (`.tsx`, `.vue`, `.svelte`, …).
    pub extensions: Vec<String>,
    /// The `capabilities` sub-object from §7 (`suspense`, `islands`, `hmr`,
    /// optional `rsc?`). Kept as `Value` so new fields flow through without
    /// a schema change here.
    pub capabilities: Value,
}

/// Host wrapper around a `Pool` for the two framework-adapter ops.
pub struct FrameworkHost {
    pool: Arc<dyn Pool>,
}

impl FrameworkHost {
    pub fn new(pool: Arc<dyn Pool>) -> Self {
        Self { pool }
    }

    /// Load `config_path`, evaluate it in the worker, extract the framework
    /// adapter, and return its descriptor.
    ///
    /// # Errors
    ///
    /// - `JSH-FRAMEWORK`: the worker reported an error (bad path, missing
    ///   `framework` export, failed dynamic import, etc.).
    /// - `JSH-FRAMEWORK`: the worker's response was not valid JSON or did not
    ///   match `FrameworkDescriptor`.
    pub async fn load_config(&self, config_path: &str) -> Result<FrameworkDescriptor> {
        let input = CallInput {
            payload: serde_json::json!({ "path": config_path }),
            headers: std::collections::BTreeMap::default(),
            has_body: false,
            request_id: format!("framework:load:{config_path}"),
            route: None,
        };
        let entry = EntryRef {
            kind: "framework:load".into(),
            module: String::new(),
            export: String::new(),
        };
        let mut stream = self.pool.call(entry, input).await?;
        let bytes = stream.collect().await?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|e| {
            crate::err(
                "JSH-FRAMEWORK",
                format!("framework:load returned invalid JSON: {e}"),
            )
        })?;
        if let Some(err_msg) = v.get("__oxide_error").and_then(|x| x.as_str()) {
            return Err(crate::err("JSH-FRAMEWORK", err_msg.to_string()));
        }
        let descriptor: FrameworkDescriptor = serde_json::from_value(v).map_err(|e| {
            crate::err(
                "JSH-FRAMEWORK",
                format!("framework descriptor shape unexpected: {e}"),
            )
        })?;
        Ok(descriptor)
    }

    /// Render `input` through the adapter the config at `config_path` exports.
    /// The worker emits the adapter's HTML as chunked raw bytes; this method
    /// collects those chunks and returns the UTF-8 string. Use
    /// `render_streaming` when the caller wants to consume chunks as they
    /// arrive.
    ///
    /// # Errors
    ///
    /// - `JSH-FRAMEWORK`: the worker reported an error, the response was not
    ///   valid JSON, or the response was missing its `html` field.
    pub async fn render(&self, config_path: &str, mut input: Value) -> Result<String> {
        // §6.4 / WP-B3: the worker destructures `{ path, input, components }`
        // from the payload. `to_payload` nests `components` inside `input`;
        // hoist it to the payload level so both the Node worker
        // (`dispatchFrameworkRender`) and the V8 dispatcher see it.
        // Without this, `input.components` is set but the resolver is
        // never built and every real-SSR render emits 500.
        let components = input.as_object_mut().and_then(|o| o.remove("components"));
        let route_key = input
            .get("route")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        // §20: the render envelope carries the request's `trace`/`headers` —
        // stamp the validated traceparent into CallInput.headers before the
        // envelope nests into the payload, so the worker's `fetch` op can
        // propagate it (empty map = untraced, nothing fabricated).
        let trace_headers = crate::trace::payload_trace_headers(&input);
        let payload = match components {
            Some(c) => serde_json::json!({
                "path": config_path, "input": input, "components": c
            }),
            None => serde_json::json!({ "path": config_path, "input": input }),
        };
        let call_input = CallInput {
            payload,
            headers: trace_headers,
            has_body: false,
            request_id: format!("framework:render:{config_path}"),
            // PERF-02: affinity key = the route being rendered.
            route: route_key,
        };
        let entry = EntryRef {
            kind: "framework:render".into(),
            module: String::new(),
            export: String::new(),
        };
        let mut stream = self.pool.call(entry, call_input).await?;
        let bytes = stream.collect().await?;
        // The worker emits raw HTML bytes (chunked or complete). Decode as
        // UTF-8 and return. Errors inside the adapter are delivered as
        // CallErr frames, which `.collect()` has already turned into Err,
        // so we do not need a `__oxide_error` sentinel in the payload.
        String::from_utf8(bytes.to_vec()).map_err(|e| {
            crate::err(
                "JSH-FRAMEWORK",
                format!("framework:render returned non-UTF-8 bytes: {e}"),
            )
        })
    }

    /// Streaming variant of `render`: hands back the raw [`CallStream`]
    /// from the pool without collecting it. This is the low-level primitive
    /// a hyper-body writer wants — pull a chunk, write it, pull the next.
    ///
    /// # Wire shape
    ///
    /// The worker's `framework:render` op emits `call_chunk` frames whose
    /// concatenated base64 payloads decode to raw UTF-8 HTML bytes. The
    /// `CallStream::Chunked` variant this returns has already decoded
    /// base64; iterating it yields byte chunks of the HTML directly, in
    /// order. Concatenating all chunks yields exactly what `render`
    /// returns as a string.
    ///
    /// # Contract
    ///
    /// Callers **must** drain the stream to EOF. Leaving it un-drained keeps
    /// the channel alive, holding a worker slot in the pool.
    ///
    /// # Errors
    /// Returns a `JSH-FRAMEWORK` error when the framework load/call fails or the worker response is malformed.
    pub async fn render_streaming(
        &self,
        config_path: &str,
        mut input: Value,
    ) -> Result<CallStream> {
        // §6.4 / WP-B3: same hoist as `render` — the worker sees
        // `{ path, input, components }`, not `{ path, input: {..., components} }`.
        let components = input.as_object_mut().and_then(|o| o.remove("components"));
        let route_key = input
            .get("route")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        // §20: the render envelope carries the request's `trace`/`headers` —
        // stamp the validated traceparent into CallInput.headers before the
        // envelope nests into the payload, so the worker's `fetch` op can
        // propagate it (empty map = untraced, nothing fabricated).
        let trace_headers = crate::trace::payload_trace_headers(&input);
        let payload = match components {
            Some(c) => serde_json::json!({
                "path": config_path, "input": input, "components": c
            }),
            None => serde_json::json!({ "path": config_path, "input": input }),
        };
        let call_input = CallInput {
            payload,
            headers: trace_headers,
            has_body: false,
            request_id: format!("framework:render:{config_path}"),
            // PERF-02: affinity key = the route being rendered.
            route: route_key,
        };
        let entry = EntryRef {
            kind: "framework:render".into(),
            module: String::new(),
            export: String::new(),
        };
        self.pool.call(entry, call_input).await
    }

    /// Run the fused middleware → loader → render pipeline in one worker
    /// call. The worker returns a metadata envelope (middleware verdict,
    /// loader outputs, timings) on a tagged chunk stream followed by the
    /// render HTML bytes and any deferred settles; this decodes the frames
    /// into a metadata value, an HTML stream and a settle receiver.
    ///
    /// # Errors
    /// Returns a `JSH-FRAMEWORK` error when the call fails, the metadata
    /// frame is malformed, or the adapter throws before its first chunk.
    pub async fn render_pipeline(
        &self,
        config_path: &str,
        mut input: Value,
        middleware: Value,
        loader: Value,
    ) -> Result<FrameworkPipelineRender> {
        let components = input.as_object_mut().and_then(|o| o.remove("components"));
        let route_key = input
            .get("route")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let trace_headers = crate::trace::payload_trace_headers(&input);
        let mut payload = serde_json::json!({
            "path": config_path,
            "input": input,
            "middleware": middleware,
            "loader": loader,
        });
        if let Some(c) = components
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("components".into(), c);
        }
        let call_input = CallInput {
            payload,
            headers: trace_headers,
            has_body: false,
            request_id: format!("framework:pipeline:{config_path}"),
            route: route_key,
        };
        let entry = EntryRef {
            kind: "framework:pipeline".into(),
            module: String::new(),
            export: String::new(),
        };
        let stream = self.pool.call(entry, call_input).await?;
        let mut rx = match stream {
            CallStream::Chunked(rx) => rx,
            CallStream::Complete(_) => {
                return Err(crate::err(
                    "JSH-FRAMEWORK",
                    "framework:pipeline returned an unexpected complete response",
                ));
            }
        };
        let first = rx.recv().await.ok_or_else(|| {
            crate::err(
                "JSH-FRAMEWORK",
                "framework:pipeline ended before its metadata frame",
            )
        })??;
        if first.first() != Some(&0) {
            return Err(crate::err(
                "JSH-FRAMEWORK",
                "framework:pipeline metadata frame is malformed",
            ));
        }
        let meta: Value = serde_json::from_slice(&first[1..]).map_err(|e| {
            crate::err(
                "JSH-FRAMEWORK",
                format!("framework:pipeline returned invalid metadata JSON: {e}"),
            )
        })?;
        let has_settles = meta
            .get("loaders")
            .and_then(|l| l.get("has_settles"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (html_tx, mut html_rx) = tokio::sync::mpsc::channel::<Result<Bytes>>(16);
        let (settle_tx, settle_rx) = tokio::sync::mpsc::channel::<Value>(16);
        tokio::spawn(async move {
            while let Some(item) = rx.recv().await {
                match item {
                    Ok(bytes) => {
                        if bytes.is_empty() {
                            continue;
                        }
                        let tag = bytes[0];
                        let data = bytes.slice(1..);
                        match tag {
                            1 => {
                                if html_tx.send(Ok(data)).await.is_err() {
                                    break;
                                }
                            }
                            2 => {
                                let e = match serde_json::from_slice::<Value>(&data) {
                                    Ok(v) => {
                                        let code: &'static str =
                                            match v.get("code").and_then(Value::as_str) {
                                                Some("JSH-COMPONENTS") => "JSH-COMPONENTS",
                                                _ => "JSH-FRAMEWORK",
                                            };
                                        crate::err(
                                            code,
                                            v.get("message")
                                                .and_then(Value::as_str)
                                                .unwrap_or("framework:render failed")
                                                .to_string(),
                                        )
                                    }
                                    Err(_) => crate::err(
                                        "JSH-FRAMEWORK",
                                        "framework:render failed".to_string(),
                                    ),
                                };
                                let _ = html_tx.send(Err(e)).await;
                                break;
                            }
                            3 => {
                                if let Ok(v) = serde_json::from_slice::<Value>(&data) {
                                    let _ = settle_tx.send(v).await;
                                }
                            }
                            _ => {}
                        }
                    }
                    Err(e) => {
                        let _ = html_tx.send(Err(e)).await;
                        break;
                    }
                }
            }
        });
        match html_rx.recv().await {
            Some(Ok(first)) => {
                let rest = futures::stream::poll_fn(move |cx| html_rx.poll_recv(cx));
                let head = futures::stream::once(async move { Ok(first) });
                let stream: RenderStream = Box::pin(head.chain(rest));
                Ok(FrameworkPipelineRender {
                    meta,
                    stream,
                    settles: has_settles.then_some(settle_rx),
                })
            }
            Some(Err(e)) => Err(e),
            None => {
                let stream: RenderStream = Box::pin(futures::stream::empty());
                Ok(FrameworkPipelineRender {
                    meta,
                    stream,
                    settles: has_settles.then_some(settle_rx),
                })
            }
        }
    }

    /// Bump the worker's module-generation counter (spec §13.3). Every
    /// subsequent `import()` in the worker is tagged with `?v=<gen>`, so Node
    /// re-evaluates cached modules. The dev server calls this when a watched
    /// source file changes; the next render or loader call sees the new code.
    ///
    /// Returns the new generation. Idempotent from the caller's perspective
    /// (each call bumps once); cost is one round-trip to the worker.
    ///
    /// # Errors
    /// Returns a `JSH-FRAMEWORK` error when the worker round-trip fails or its response is missing the `generation` field.
    pub async fn invalidate(&self) -> Result<u64> {
        let input = CallInput {
            payload: serde_json::json!({}),
            headers: std::collections::BTreeMap::default(),
            has_body: false,
            request_id: "framework:invalidate".to_string(),
            route: None,
        };
        let entry = EntryRef {
            kind: "framework:invalidate".into(),
            module: String::new(),
            export: String::new(),
        };
        let mut stream = self.pool.call(entry, input).await?;
        let bytes = stream.collect().await?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|e| {
            crate::err(
                "JSH-FRAMEWORK",
                format!("framework:invalidate returned invalid JSON: {e}"),
            )
        })?;
        if let Some(err_msg) = v.get("__oxide_error").and_then(|x| x.as_str()) {
            return Err(crate::err("JSH-FRAMEWORK", err_msg.to_string()));
        }
        v.get("generation")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                crate::err(
                    "JSH-FRAMEWORK",
                    "framework:invalidate response missing `generation`",
                )
            })
    }

    /// Bump the module-generation counter on every worker in the pool.
    ///
    /// # Errors
    /// Returns a `JSH-FRAMEWORK` error when broadcasting the invalidation to any worker fails.
    pub async fn invalidate_all(&self) -> Result<u64> {
        // §DX-broadcast: bump __oxideGeneration on EVERY worker.
        // A plain loop of `invalidate()` hits the same worker repeatedly
        // (choose_worker picks the same least-loaded one), leaving the
        // others with stale module caches. When a render lands on a stale
        // worker it serves pre-edit HTML while the rebuilt client chunk
        // serves post-edit JS — a hydration mismatch: the "flash of change
        // then revert". Route hints force per-worker dispatch so every
        // isolate actually re-imports `?v=N`.
        let n_workers = self.pool.stats().workers.max(1);
        let mut max_gen = 0u64;
        let mut any_ok = false;
        let mut failed = 0usize;
        for i in 0..n_workers {
            let input = CallInput {
                payload: serde_json::json!({}),
                headers: std::collections::BTreeMap::default(),
                has_body: false,
                request_id: format!("framework:invalidate:{i}"),
                route: Some(format!("__oxide_broadcast_worker_{i}")),
            };
            let entry = EntryRef {
                kind: "framework:invalidate".into(),
                module: String::new(),
                export: String::new(),
            };
            match self.pool.call(entry, input).await {
                Ok(mut stream) => {
                    if let Ok(bytes) = stream.collect().await
                        && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
                        && let Some(g) = v.get("generation").and_then(serde_json::Value::as_u64)
                    {
                        max_gen = max_gen.max(g);
                        any_ok = true;
                    }
                }
                Err(e) => {
                    failed += 1;
                    tracing::warn!(worker = i, code = %e.0.code, error = %e.0.message, "invalidate failed for worker");
                }
            }
        }
        if any_ok {
            tracing::info!(
                workers = n_workers,
                failed,
                generation = max_gen,
                "framework:invalidate_all"
            );
            Ok(max_gen)
        } else {
            Err(crate::err(
                "JSH-FRAMEWORK",
                format!("invalidate_all: all {n_workers} workers failed"),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallStream, JsHost, PoolConfig, ScriptedHost};
    use bytes::Bytes;
    use serde_json::json;

    /// A `ScriptedHost` that mimics the worker's responses for both ops.
    fn host_with(
        kind_responses: impl Fn(&str, &Value) -> Value + Send + Sync + 'static,
    ) -> Arc<dyn Pool> {
        let host = ScriptedHost::with_handler(Arc::new(move |entry, input| {
            let v = kind_responses(&entry.kind, &input.payload);
            let bytes = serde_json::to_vec(&v).unwrap();
            Ok(CallStream::Complete(Bytes::from(bytes)))
        }));
        host.tooling_pool(PoolConfig::default()).unwrap()
    }

    #[tokio::test]
    async fn load_config_round_trips_descriptor() {
        let pool = host_with(|kind, payload| {
            assert_eq!(kind, "framework:load");
            assert_eq!(payload["path"], "/abs/oxide.config.ts");
            json!({
                "name": "react",
                "extensions": [".tsx"],
                "capabilities": { "suspense": "native", "islands": true, "hmr": "refresh" }
            })
        });
        let h = FrameworkHost::new(pool);
        let d = h.load_config("/abs/oxide.config.ts").await.unwrap();
        assert_eq!(d.name, "react");
        assert_eq!(d.extensions, vec![".tsx"]);
        assert_eq!(d.capabilities["suspense"], "native");
        assert_eq!(d.capabilities["islands"], true);
    }

    #[tokio::test]
    async fn load_config_surfaces_worker_error() {
        let pool = host_with(
            |_kind, _payload| json!({ "__oxide_error": "config at /x has no framework export" }),
        );
        let h = FrameworkHost::new(pool);
        let err = h.load_config("/x").await.unwrap_err();
        assert_eq!(err.0.code, "JSH-FRAMEWORK");
        assert!(
            err.0.message.contains("no framework export"),
            "{}",
            err.0.message
        );
    }

    #[tokio::test]
    async fn render_returns_html() {
        // The wire carries raw HTML bytes now (no JSON envelope). The mock
        // returns a `CallStream::Complete` with those bytes; `render` decodes
        // them as a UTF-8 string.
        // The wire carries raw HTML bytes now. Use a ScriptedHost whose
        // handler returns a `CallStream::Complete` with those bytes.
        let host = ScriptedHost::with_handler(Arc::new(|_entry, _input| {
            Ok(CallStream::Complete(Bytes::from_static(
                b"<!doctype html><html><body>Hello</body></html>",
            )))
        }));
        let pool = host.tooling_pool(PoolConfig::default()).unwrap();
        let h = FrameworkHost::new(pool);
        let html = h
            .render(
                "/abs/oxide.config.ts",
                json!({ "route": "routes/index", "url": "/", "params": {}, "data": {}, "head": {} }),
            )
            .await
            .unwrap();
        assert!(html.contains("Hello"));
        assert!(html.starts_with("<!doctype html>"));
    }

    #[tokio::test]
    async fn render_surfaces_adapter_throw_as_jsh_framework() {
        // Adapter failures are delivered as CallErr frames; the pool's
        // `.collect()` surfaces them as Err from render().
        let host = ScriptedHost::with_handler(Arc::new(|_entry, _input| {
            Err(crate::err("JSH-FRAMEWORK", "framework:render failed: Boom"))
        }));
        let pool = host.tooling_pool(PoolConfig::default()).unwrap();
        let h = FrameworkHost::new(pool);
        let err = h.render("/x", json!({})).await.unwrap_err();
        assert_eq!(err.0.code, "JSH-FRAMEWORK");
        assert!(err.0.message.contains("Boom"), "{}", err.0.message);
    }

    /// Build a pool whose `framework:render` returns a `CallStream::Chunked`
    /// over the given byte chunks.
    ///
    /// The chunk `Vec<Vec<u8>>` is captured by move; each call to the
    /// scripted handler re-sends the same chunk sequence over a fresh
    /// channel. `try_send` with a buffer of 16 is enough for the small
    /// fixtures these tests use (3-4 chunks), so the sync handler completes
    /// without needing an async context.
    ///
    /// Note: previous drafts of this helper took `Vec<&'static [u8]>` and
    /// constructed the chunks from raw string literals — that's a footgun
    /// because `br#"..."#`'s closing delimiter is `"#`, so any literal that
    /// ends in `"` loses that character. Tests build the chunk bytes via
    /// `serde_json::to_vec` instead, which sidesteps the issue entirely.
    fn chunked_pool(chunks: Vec<Vec<u8>>) -> Arc<dyn Pool> {
        let host = ScriptedHost::with_handler(Arc::new(move |_entry, _input| {
            let (tx, rx) = tokio::sync::mpsc::channel::<crate::Result<Bytes>>(16);
            for c in &chunks {
                tx.try_send(Ok(Bytes::copy_from_slice(c)))
                    .expect("chunk fits in buffer");
            }
            drop(tx); // closes the channel; rx yields all buffered items then None
            Ok(CallStream::Chunked(rx))
        }));
        host.tooling_pool(PoolConfig::default()).unwrap()
    }

    /// Split a JSON `Value` into three chunks by byte length, use the pool,
    /// and return the chunks so tests can also assert on the exact split.
    /// Split points are chosen to fall mid-token (arbitrary), which is the
    /// interesting case for a stream chunker.
    fn split3(bytes: &[u8]) -> Vec<Vec<u8>> {
        // Split at ~1/3 and ~2/3 of the byte length; if the input is too
        // short, still return three chunks (the middle may be empty).
        let n = bytes.len();
        let a = n / 3;
        let b = (2 * n) / 3;
        vec![
            bytes[..a].to_vec(),
            bytes[a..b].to_vec(),
            bytes[b..].to_vec(),
        ]
    }

    #[tokio::test]
    async fn render_streaming_preserves_chunk_boundaries() {
        // The wire carries raw UTF-8 HTML bytes; split them into three
        // arbitrary byte-slices and stream. Reassembly must equal the
        // original HTML.
        let html = b"<h1>Chunk</h1>".to_vec();
        let chunks = split3(&html);
        let pool = chunked_pool(chunks.clone());
        let h = FrameworkHost::new(pool);
        let mut s = h
            .render_streaming("/abs/config.mjs", json!({}))
            .await
            .unwrap();

        match &mut s {
            CallStream::Chunked(rx) => {
                let c1 = rx.recv().await.unwrap().unwrap();
                let c2 = rx.recv().await.unwrap().unwrap();
                let c3 = rx.recv().await.unwrap().unwrap();
                assert_eq!(c1.as_ref(), chunks[0].as_slice());
                assert_eq!(c2.as_ref(), chunks[1].as_slice());
                assert_eq!(c3.as_ref(), chunks[2].as_slice());
                assert!(rx.recv().await.is_none(), "channel closed after 3 chunks");

                // Reassembly yields exactly the original HTML.
                let mut buf = Vec::new();
                buf.extend_from_slice(&c1);
                buf.extend_from_slice(&c2);
                buf.extend_from_slice(&c3);
                assert_eq!(buf, html, "reassembled bytes match the original HTML");
                assert_eq!(std::str::from_utf8(&buf).unwrap(), "<h1>Chunk</h1>");
            }
            other @ CallStream::Complete(_) => {
                panic!("expected Chunked, got {:?}", std::mem::discriminant(other))
            }
        }
    }

    #[tokio::test]
    async fn render_streaming_complete_variant_passes_through() {
        // The pool can return `Complete(bytes)` for small payloads. In the
        // new wire those bytes are raw HTML, not JSON.
        let host = ScriptedHost::with_handler(Arc::new(|_e, _i| {
            Ok(CallStream::Complete(Bytes::from_static(
                b"<h1>complete</h1>",
            )))
        }));
        let pool = host.tooling_pool(PoolConfig::default()).unwrap();
        let h = FrameworkHost::new(pool);
        let mut s = h
            .render_streaming("/abs/config.mjs", json!({}))
            .await
            .unwrap();
        match &mut s {
            CallStream::Complete(bytes) => {
                assert_eq!(bytes.as_ref(), b"<h1>complete</h1>");
            }
            other @ CallStream::Chunked(_) => {
                panic!("expected Complete, got {:?}", std::mem::discriminant(other))
            }
        }
    }

    #[tokio::test]
    async fn render_streaming_error_via_call_err() {
        // Adapter errors travel as CallErr frames; `CallStream::collect`
        // and `render` both surface them as Err. Verifies that a failing
        // adapter is reported to the caller rather than silently yielding
        // an empty HTML string.
        let host =
            ScriptedHost::with_handler(Arc::new(|_e, _i| Err(crate::err("JSH-FRAMEWORK", "boom"))));
        let pool = host.tooling_pool(PoolConfig::default()).unwrap();
        let h = FrameworkHost::new(pool);
        let err = h
            .render("/x", json!({}))
            .await
            .expect_err("adapter failure must surface");
        assert_eq!(err.0.code, "JSH-FRAMEWORK");
        assert!(err.0.message.contains("boom"), "{}", err.0.message);
    }

    #[tokio::test]
    async fn render_still_works_on_chunked_pool() {
        // Regression: `render` (which collects) must keep working when the
        // pool returns a Chunked stream of raw HTML bytes.
        let html_bytes = b"<h1>full</h1>".to_vec();
        let pool = chunked_pool(split3(&html_bytes));
        let h = FrameworkHost::new(pool);
        let html = h.render("/x", json!({})).await.unwrap();
        assert_eq!(html, "<h1>full</h1>");
    }

    #[tokio::test]
    async fn invalidate_bumps_generation() {
        let pool = host_with(|kind, payload| {
            assert_eq!(kind, "framework:invalidate");
            assert!(payload.is_object(), "payload: {payload}");
            json!({ "generation": 1 })
        });
        let h = FrameworkHost::new(pool);
        let generation = h.invalidate().await.unwrap();
        assert_eq!(generation, 1);
    }

    #[tokio::test]
    async fn invalidate_surfaces_worker_error() {
        let pool =
            host_with(|_kind, _payload| json!({ "__oxide_error": "invalidate not supported" }));
        let h = FrameworkHost::new(pool);
        let err = h.invalidate().await.unwrap_err();
        assert_eq!(err.0.code, "JSH-FRAMEWORK");
        assert!(err.0.message.contains("not supported"), "{}", err.0.message);
    }

    #[tokio::test]
    async fn invalidate_rejects_missing_generation() {
        let pool = host_with(|_kind, _payload| json!({}));
        let h = FrameworkHost::new(pool);
        let err = h.invalidate().await.unwrap_err();
        assert_eq!(err.0.code, "JSH-FRAMEWORK");
        assert!(err.0.message.contains("missing `generation`"));
    }

    #[tokio::test]
    async fn render_pipeline_decodes_meta_html_and_settles() {
        use futures::StreamExt as _;
        let host = ScriptedHost::with_handler(Arc::new(|entry, input| {
            assert_eq!(entry.kind, "framework:pipeline");
            assert_eq!(input.payload["path"], "/x/oxide.config.ts");
            assert_eq!(input.payload["middleware"]["layers"][0], "/x/mw.ts");
            let meta = json!({
                "middleware": { "error": null, "short": false, "status": 200, "headers": [], "locals": {} },
                "loaders": { "outputs": [], "failed": null, "short_circuit": false, "has_settles": true },
                "middleware_ms": 0.5,
                "load_ms": 1.25,
            });
            let frame = |tag: u8, body: &[u8]| {
                let mut v = vec![tag];
                v.extend_from_slice(body);
                bytes::Bytes::from(v)
            };
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            tx.try_send(Ok(frame(0, &serde_json::to_vec(&meta).unwrap())))
                .unwrap();
            tx.try_send(Ok(frame(1, b"<h1>"))).unwrap();
            tx.try_send(Ok(frame(
                3,
                &serde_json::to_vec(&json!({"deferredSettle": {"id": "1", "value": 7}})).unwrap(),
            )))
            .unwrap();
            tx.try_send(Ok(frame(1, b"</h1>"))).unwrap();
            drop(tx);
            Ok(CallStream::Chunked(rx))
        }));
        let pool = host.tooling_pool(PoolConfig::default()).unwrap();
        let h = FrameworkHost::new(pool);
        let rendered = h
            .render_pipeline(
                "/x/oxide.config.ts",
                json!({ "route": "r", "url": "/", "params": {}, "data": {}, "head": {} }),
                json!({ "layers": ["/x/mw.ts"] }),
                json!({ "nodes": [] }),
            )
            .await
            .unwrap();
        assert_eq!(rendered.meta["load_ms"], 1.25);
        let mut html = Vec::new();
        let mut stream = rendered.stream;
        while let Some(item) = stream.next().await {
            html.extend_from_slice(&item.unwrap());
        }
        assert_eq!(html, b"<h1></h1>");
        let mut settles = rendered.settles.expect("settles receiver");
        assert_eq!(settles.recv().await.unwrap()["deferredSettle"]["id"], "1");
    }

    #[tokio::test]
    async fn render_pipeline_surfaces_early_render_error() {
        let host = ScriptedHost::with_handler(Arc::new(|_entry, _payload| {
            let meta = json!({
                "middleware": { "error": null, "short": false, "status": 200, "headers": [], "locals": {} },
                "loaders": { "outputs": [], "failed": null, "short_circuit": false, "has_settles": false },
                "middleware_ms": 0.0,
                "load_ms": 0.0,
            });
            let mut meta_frame = vec![0u8];
            meta_frame.extend_from_slice(&serde_json::to_vec(&meta).unwrap());
            let mut err_frame = vec![2u8];
            err_frame.extend_from_slice(
                &serde_json::to_vec(&json!({"code": "JSH-FRAMEWORK", "message": "boom"})).unwrap(),
            );
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            tx.try_send(Ok(bytes::Bytes::from(meta_frame))).unwrap();
            tx.try_send(Ok(bytes::Bytes::from(err_frame))).unwrap();
            drop(tx);
            Ok(CallStream::Chunked(rx))
        }));
        let pool = host.tooling_pool(PoolConfig::default()).unwrap();
        let h = FrameworkHost::new(pool);
        let err = h
            .render_pipeline("/x", json!({}), json!({}), json!({}))
            .await
            .err()
            .expect("early render error");
        assert_eq!(err.0.code, "JSH-FRAMEWORK");
        assert_eq!(err.0.message, "boom");
    }
}
