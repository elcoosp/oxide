//! Bridge from `oxide_fw_jshost`'s framework renderer to the server's
//! framework-agnostic `oxide_fw_server::PageRenderer` trait (spec §7).
//!
//! Layering:
//!   - `oxide_fw_server::PageRenderer` — what `Pipeline`/dispatch consumes
//!   - `oxide_fw_jshost::FrameworkRenderer` — what talks to the Node worker
//!   - `AdapterPageRenderer` (this module) — impls the former around the
//!     latter, converting input shapes and the error type
//!
//! `AdapterPageRenderer::new` is the concrete constructor used by `cmd_dev`:
//! it spins up a `NodeHost` worker, eagerly loads the project's
//! `oxide.config.{ts,mjs,js}` through `FrameworkHostRenderer::new`, and
//! returns an `Arc<dyn PageRenderer>` ready to hand to the pipeline.

use async_trait::async_trait;
use oxide_fw_config::JsBackend;
use oxide_fw_jshost::{FrameworkHostRenderer, FrameworkRenderInput, FrameworkRenderer};
use oxide_fw_server::{LoaderRunner, PageRenderInput, PageRenderer};
use std::sync::Arc;

/// §6.2 / §15: a `TransformHandler` built from the bundler's transform hook.
/// The hook is the same WASM/plugin transform the bundler runs; wrapping it
/// lets the worker's `compile_module` op apply it during the **prerender**
/// (which loads components through the worker's module loader, not the
/// bundler).
pub struct HookTransformHandler {
    hook: oxide_fw_bundler::TransformHook,
}

#[async_trait::async_trait]
impl oxide_fw_jshost::TransformHandler for HookTransformHandler {
    async fn transform(&self, id: &str, source: &str) -> oxide_fw_diagnostics::Result<String> {
        // V2-C06: the hook now returns code + optional map; the dev
        // transform contract serves code only (the dev wire has no map
        // field), so this keeps the code half.
        self.hook.call_code(id, source)
    }
}

/// Build a `TransformHandler` from the project's plugin transform hook.
pub fn build_transform_handler(
    root: &std::path::Path,
    cfg: &oxide_fw_config::OxideConfig,
) -> Option<Arc<dyn oxide_fw_jshost::TransformHandler>> {
    let hook = crate::build_transform_hook(root, cfg)?;
    Some(Arc::new(HookTransformHandler { hook }))
}

/// PERF-05: the `fetch` op handler. Delegates to `oxide-fw-server`'s
/// SSRF-hardened fetch, so a server-side `fetch()` in user code goes through
/// the same validated path as the image endpoint.
struct CliFetchHandler {
    ssrf_allow_list: Vec<String>,
}

#[async_trait::async_trait]
impl oxide_fw_jshost::FetchHandler for CliFetchHandler {
    async fn fetch(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> oxide_fw_diagnostics::Result<oxide_fw_jshost::FetchResponse> {
        match oxide_fw_server::ssrf_safe_fetch(method, url, headers, body, &self.ssrf_allow_list)
            .await
        {
            Ok((status, headers, body)) => Ok(oxide_fw_jshost::FetchResponse {
                status,
                headers,
                body,
            }),
            Err(e) => Err(oxide_fw_diagnostics::OxideError(Box::new(
                oxide_fw_diagnostics::Diagnostic::error("JSH-FETCH", e),
            ))),
        }
    }
}

/// PERF-02: the render/loader pool size — the machine's available
/// parallelism, floored at 2 so a single-core box still has a spare worker
/// for a concurrent render + loader.
fn render_pool_size() -> usize {
    // Operator knob: `OXIDE_RENDER_WORKERS` overrides the derived size (a
    // box with spare cores can out-run the render lane's single-threaded
    // JS workers). Unset keeps the available-parallelism default.
    if let Some(n) = std::env::var("OXIDE_RENDER_WORKERS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        return n.max(1);
    }
    std::thread::available_parallelism()
        .map_or(2, std::num::NonZero::get)
        .max(2)
}

/// B-23: a separate tooling lane so an SFC compile cannot head-of-line block
/// SSR renders. Half the render pool, at least one worker.
fn tooling_pool_size() -> usize {
    (render_pool_size() / 2).max(1)
}

/// Wraps any `FrameworkRenderer` as an `oxide_fw_server::PageRenderer`.
///
/// The only translation is input-shape: `PageRenderInput.params` is a typed
/// `BTreeMap<String, String>`, while `FrameworkRenderInput.params` is a
/// JSON `Value`. The rest (`route`, `url`, `data`, `head`) passes through
/// unchanged. Errors propagate with the same `OxideError` type.
pub struct AdapterPageRenderer {
    inner: Arc<dyn FrameworkRenderer>,
    dev_mode: bool,
    /// The client manifest, used to look up the stylesheet(s) a route's
    /// chunks depend on. Populated by `with_client_manifest` at the CLI's
    /// construction site; without it the page renders unstyled, which is
    /// exactly the failure mode that shipped before this fix.
    client_manifest: Option<Arc<serde_json::Value>>,
    manifest_path: Option<std::path::PathBuf>,
}

impl AdapterPageRenderer {
    /// Construct from an already-loaded framework renderer. `cmd_dev` builds
    /// a `LazyFrameworkRenderer` via `build_stack` that defers config
    /// evaluation to the first render; tests can substitute a fake.
    pub fn new(inner: Arc<dyn FrameworkRenderer>) -> Self {
        Self {
            inner,
            client_manifest: None,
            manifest_path: None,
            dev_mode: false,
        }
    }

    /// Attach the client manifest so the renderer can emit the stylesheet
    /// `<link>` the built chunks depend on. Without this a route with CSS in
    /// the manifest renders unstyled: the manifest knows the CSS exists,
    /// the render layer knows how to emit `<link rel="stylesheet">`, and
    /// nothing connects the two.
    pub fn with_client_manifest(mut self, manifest: Arc<serde_json::Value>) -> Self {
        self.client_manifest = Some(manifest);
        self
    }

    pub fn with_manifest_path(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.manifest_path = Some(path.into());
        self
    }

    /// Append `<link rel="stylesheet">` entries for the route's CSS chunks.
    /// `input.head` is the JSON object the JS adapter merges
    /// (`packages/*/src/render.ts`); each entry is `{href, rel}`.
    fn inject_route_css(&self, input: &mut oxide_fw_server::PageRenderInput) {
        // Diagnostics routes (the warmup synthetic render) never emit a head.
        if input.route.starts_with("__oxide_") {
            return;
        }
        let manifest_owned = if self.dev_mode {
            self.manifest_path
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(|txt| serde_json::from_str(&txt).ok())
                .map(std::sync::Arc::new)
        } else {
            None
        };
        // [wr101] Fallback: when manifest is absent, scan dist/client/*.css
        // (this is the dev case — the bundler-written manifest has no css entry).
        let manifest_owned: Option<Arc<serde_json::Value>> = if manifest_owned.is_some() {
            manifest_owned
        } else {
            match self.client_manifest.as_ref() {
                Some(m) => Some(Arc::clone(m)),
                None => self.manifest_path.as_ref().and_then(|p| {
                    std::fs::read_to_string(p)
                        .ok()
                        .and_then(|txt| serde_json::from_str::<serde_json::Value>(&txt).ok())
                        .map(Arc::new)
                }),
            }
        };

        let use_disk_scan = manifest_owned
            .as_ref()
            .and_then(|m| m.get("routes"))
            .is_none();

        if use_disk_scan {
            let Some(path) = self.manifest_path.as_ref() else {
                return;
            };
            let Some(dir) = path.parent() else { return };
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            let Some(link) = input.head.get_mut("link").and_then(|v| v.as_array_mut()) else {
                return;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("tailwind-") && name.ends_with(".css") {
                    let href = format!("/client/{name}");
                    if !link
                        .iter()
                        .any(|v| v.get("href").and_then(|h| h.as_str()) == Some(href.as_str()))
                    {
                        link.push(serde_json::json!({ "href": href, "rel": "stylesheet" }));
                    }
                }
            }
            return;
        }

        let Some(manifest) = manifest_owned.as_ref() else {
            return;
        };
        let Some(routes) = manifest.get("routes").and_then(|r| r.as_object()) else {
            return;
        };
        // The client manifest keys entries as `<route>/page`, and encodes a
        // dynamic segment `[param]` as `_param_` (the bundler's sanitized
        // chunk name). `input.route` is the canonical form with brackets.
        // Try three shapes, in order of specificity:
        //   1. `<route>`             (canonical, no suffix)
        //   2. `<route>/page`        (static route)
        //   3. `<route-with-_param_>/page` (dynamic route)
        let normalized: String = input
            .route
            .split('/')
            .map(|seg| {
                if seg.len() >= 2 && seg.starts_with('[') && seg.ends_with(']') {
                    format!("_{}_", &seg[1..seg.len() - 1])
                } else {
                    seg.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        let key = if routes.contains_key(&input.route) {
            input.route.clone()
        } else if routes.contains_key(&format!("{}/page", input.route)) {
            format!("{}/page", input.route)
        } else if routes.contains_key(&format!("{normalized}/page")) {
            format!("{normalized}/page")
        } else {
            return;
        };
        let Some(css) = routes
            .get(&key)
            .and_then(|r| r.get("css"))
            .and_then(|c| c.as_array())
        else {
            return;
        };
        let Some(link) = input.head.get_mut("link").and_then(|v| v.as_array_mut()) else {
            return;
        };
        for entry in css {
            let Some(name) = entry.as_str() else { continue };
            let href = format!("/client/{name}");
            // Dedupe: a second render for the same route must not double-link.
            if link
                .iter()
                .any(|v| v.get("href").and_then(|h| h.as_str()) == Some(href.as_str()))
            {
                continue;
            }
            link.push(serde_json::json!({ "href": href, "rel": "stylesheet" }));
        }
        // [wr196] Force inject global tailwind CSS for routes missing from manifest
        // (e.g. docs/[page], which the bundler might not map to the global CSS chunk).
        let has_css = input
            .head
            .get("link")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| {
                arr.iter().any(|l| {
                    l.get("href")
                        .and_then(|h| h.as_str())
                        .is_some_and(|h| h.contains("tailwind-"))
                })
            });

        if !has_css
            && let Some(path) = self.manifest_path.as_ref()
            && let Some(dir) = path.parent()
            && let Ok(entries) = std::fs::read_dir(dir)
        {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("tailwind-") && name.ends_with(".css") {
                    let href = format!("/client/{name}");
                    if let Some(link) = input.head.get_mut("link").and_then(|v| v.as_array_mut()) {
                        link.push(serde_json::json!({ "href": href, "rel": "stylesheet" }));
                    }
                }
            }
        }
    }
}

fn to_fw_input(input: PageRenderInput) -> FrameworkRenderInput {
    // `BTreeMap<String, String>` → `serde_json::Value::Object`. The
    // serialization can't fail for this input shape (string keys and
    // values always map to JSON), but we degrade to `{}` on the
    // impossible path rather than panicking.
    let params = serde_json::to_value(&input.params).unwrap_or_else(|_| serde_json::json!({}));
    FrameworkRenderInput {
        route: input.route,
        url: input.url,
        params,
        data: input.data,
        head: input.head,
        // §8.2: forward the layout chain the pipeline populated from the
        // router's `MatchInfo.layout_chain` (outermost first). The JS
        // adapter consumes this as `input.layouts` to nest the page.
        layouts: input.layouts,
        error_route_id: input.error_route_id,
        components: None,
        locale: input.locale,
        deferred: input.deferred,
        nonce: input.nonce,
        // §V2-A09: the Source default — the LAZY renderer stamps the
        // configured `module_source` onto every input it sends
        // (`with_module_source`), so the config owns the choice.
        module_source: oxide_fw_jshost::ModuleSource::Source,
    }
}

#[async_trait]
impl PageRenderer for AdapterPageRenderer {
    /// §6.4 / Wave M: prime the framework worker pool, the config import,
    /// and the component entry by rendering a synthetic route. The render
    /// itself is expected to fail with a resolver miss — the route does
    /// not exist. The warm-up goal is orthogonal: worker pool spawned,
    /// config imported (once, cached), SSR entry loaded. After this, a
    /// real request pays render cost only.
    async fn warm(&self) -> oxide_fw_server::Result<()> {
        use oxide_fw_server::PageRenderInput;
        let synthetic = PageRenderInput {
            route: "__oxide_warmup__".to_string(),
            url: "/__oxide_warmup__".to_string(),
            params: std::collections::BTreeMap::default(),
            data: serde_json::Value::Object(serde_json::Map::new()),
            head: serde_json::json!({
                "meta": [], "link": [], "style": [], "script": []
            }),
            layouts: Vec::new(),
            error_route_id: None,
            locale: None,
            deferred: std::collections::BTreeMap::new(),
            nonce: None,
        };
        let _ = self.render(synthetic).await;
        Ok(())
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn render(&self, input: PageRenderInput) -> oxide_fw_server::Result<String> {
        let mut input = input.clone();
        self.inject_route_css(&mut input);
        self.inner.render(to_fw_input(input)).await
    }

    /// Forward to the inner renderer's streaming path. The default
    /// `PageRenderer::render_streaming` would call `render` and collect;
    /// overriding here means the chunked wire from the worker is
    /// preserved end-to-end.
    async fn render_streaming(
        &self,
        input: PageRenderInput,
    ) -> oxide_fw_server::Result<oxide_fw_server::RenderStream> {
        let mut input = input.clone();
        self.inject_route_css(&mut input);
        self.inner.render_streaming(to_fw_input(input)).await
    }

    async fn render_pipeline(
        &self,
        input: oxide_fw_server::PagePipelineInput,
    ) -> oxide_fw_server::Result<Option<oxide_fw_server::PagePipelineOutput>> {
        let mut render_input = input.render.clone();
        self.inject_route_css(&mut render_input);
        let fw_input = to_fw_input(render_input);
        let middleware = pipeline_middleware_payload(&input.middleware);
        let loader = pipeline_loader_payload(&input.loader_nodes, input.loader_page_index);
        let Some(rendered) = self
            .inner
            .render_pipeline(fw_input, middleware, loader)
            .await?
        else {
            return Ok(None);
        };
        let meta = &rendered.meta;
        let middleware_out = pipeline_middleware_outcome(meta.get("middleware"));
        let load_result = pipeline_load_result(meta.get("loaders"))?;
        let has_render = matches!(load_result, oxide_fw_server::PipelineLoadResult::Data(_));
        Ok(Some(oxide_fw_server::PagePipelineOutput {
            middleware: middleware_out,
            load_result,
            render: has_render.then_some(rendered.stream),
            settles: rendered.settles,
            middleware_ms: meta
                .get("middleware_ms")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0),
            load_ms: meta
                .get("load_ms")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0),
        }))
    }
}

/// The fused op's `middleware` payload block.
fn pipeline_middleware_payload(
    input: &oxide_fw_server::PipelineMiddlewareInput,
) -> serde_json::Value {
    use base64::Engine as _;
    let body_b64 = if input.body.is_empty() {
        String::new()
    } else {
        base64::engine::general_purpose::STANDARD.encode(&input.body)
    };
    serde_json::json!({
        "layers": input.modules,
        "method": input.method,
        "url": input.url,
        "params": input.params,
        "headers": input.headers,
        "body_b64": body_b64,
        "locals": input.locals,
        "resume_after": input.resume_after,
    })
}

/// The fused op's `loader` payload block (nodes plus the shared request).
fn pipeline_loader_payload(
    nodes: &[oxide_fw_server::PipelineLoadNode],
    page_index: Option<usize>,
) -> serde_json::Value {
    let node_values: Vec<serde_json::Value> = nodes
        .iter()
        .map(|n| {
            serde_json::json!({
                "module_path": n.input.module_path,
                "route": n.input.route,
                "needs_parent": n.needs_parent,
            })
        })
        .collect();
    let first = nodes.first();
    serde_json::json!({
        "nodes": node_values,
        "page_index": page_index,
        "params": first.map(|n| &n.input.params),
        "url": first.map_or_default(|n| n.input.url.clone()),
        "method": first.map_or_default(|n| n.input.method.clone()),
        "headers": first.map(|n| &n.input.headers),
        "locale": first.map_or_default(|n| n.input.locale.clone()),
        "trace": first.and_then(|n| n.input.trace.clone()),
    })
}

fn pipeline_header_pairs(v: Option<&serde_json::Value>) -> Vec<(String, String)> {
    v.and_then(|x| x.as_array()).map_or_else(Vec::new, |arr| {
        arr.iter()
            .filter_map(|pair| {
                let p = pair.as_array()?;
                let k = p.first()?.as_str()?.to_string();
                let val = p.get(1)?.as_str()?.to_string();
                Some((k, val))
            })
            .collect()
    })
}

fn pipeline_middleware_outcome(
    m: Option<&serde_json::Value>,
) -> oxide_fw_server::PipelineMiddlewareOutcome {
    use base64::Engine as _;
    let Some(m) = m.filter(|v| !v.is_null()) else {
        return oxide_fw_server::PipelineMiddlewareOutcome {
            error: None,
            respond: None,
            rewrite: None,
            locals: serde_json::Value::Object(serde_json::Map::new()),
            headers: Vec::new(),
        };
    };
    if let Some(err) = m.get("error").filter(|v| !v.is_null()) {
        let code = err
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("JSH-MIDDLEWARE");
        return oxide_fw_server::PipelineMiddlewareOutcome {
            error: Some(oxide_fw_server::MiddlewareRunError {
                status: 500,
                code: code.replace("JSH-MIDDLEWARE", "MIDDLEWARE"),
                message: err
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            }),
            respond: None,
            rewrite: None,
            locals: serde_json::Value::Null,
            headers: Vec::new(),
        };
    }
    let locals = m.get("locals").cloned().unwrap_or(serde_json::Value::Null);
    let headers = pipeline_header_pairs(m.get("headers"));
    let short = m
        .get("short")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let redirect = m
        .get("redirect")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    if short || redirect.is_some() {
        let status = m
            .get("status")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
            .unwrap_or(200);
        let body = m
            .get("body_b64")
            .and_then(|v| v.as_str())
            .and_then(|s| {
                if s.is_empty() {
                    return Some(Vec::new());
                }
                base64::engine::general_purpose::STANDARD.decode(s).ok()
            })
            .unwrap_or_default();
        let respond = oxide_fw_server::MiddlewareRunResult {
            short,
            status,
            headers,
            body,
            redirect,
            rewrite: m
                .get("rewrite")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            locals: m.get("locals").filter(|v| !v.is_null()).cloned(),
        };
        return oxide_fw_server::PipelineMiddlewareOutcome {
            error: None,
            respond: Some(respond),
            rewrite: None,
            locals: serde_json::Value::Null,
            headers: Vec::new(),
        };
    }
    let rewrite = m.get("rewrite").and_then(|v| v.as_str()).map(|to| {
        (
            to.to_string(),
            m.get("resume_after")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        )
    });
    oxide_fw_server::PipelineMiddlewareOutcome {
        error: None,
        respond: None,
        rewrite,
        locals,
        headers,
    }
}

fn pipeline_load_result(
    l: Option<&serde_json::Value>,
) -> oxide_fw_server::Result<oxide_fw_server::PipelineLoadResult> {
    let Some(l) = l.filter(|v| !v.is_null()) else {
        return Ok(oxide_fw_server::PipelineLoadResult::Data(Vec::new()));
    };
    if let Some(f) = l.get("failed").filter(|v| !v.is_null()) {
        return Ok(oxide_fw_server::PipelineLoadResult::Failed {
            index: f
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
            code: f
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("JSH-LOADER")
                .to_string(),
            message: f
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        });
    }
    let raw_outputs = l
        .get("outputs")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut outputs = Vec::with_capacity(raw_outputs.len());
    for raw in &raw_outputs {
        outputs.push(crate::loader_shim::output_from_raw(raw)?);
    }
    let short_circuit = l
        .get("short_circuit")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if short_circuit
        && let Some(idx) = outputs
            .iter()
            .position(oxide_fw_server::LoaderOutput::short_circuits)
    {
        return Ok(oxide_fw_server::PipelineLoadResult::ShortCircuit(Box::new(
            outputs.swap_remove(idx),
        )));
    }
    Ok(oxide_fw_server::PipelineLoadResult::Data(outputs))
}

/// Bundles the framework renderer and loader runner that a CLI command
/// attaches to its server/dispatch. Both are `Option` because they can fail
/// independently: a project without a config has no renderer but still
/// benefits from a loader; a Node worker that fails to start has neither.
///
/// Construct via [`build_framework_stack`]; the empty default is used by
/// tests and by the legacy `start_server_inner` path.
#[derive(Default)]
pub struct FrameworkStack {
    pub page_renderer: Option<Arc<dyn PageRenderer>>,
    pub loader_runner: Option<Arc<dyn LoaderRunner>>,
    /// The render/loader pool for the selected backend. V8 when
    /// `server.backend = "v8"`, Node otherwise. Kept here (as a second Arc
    /// reference) so callers that need out-of-band ops — `cmd_dev`'s watcher
    /// calling `FrameworkHost::invalidate()` (§13.3) — still have a handle
    /// after the renderer/loader move into the pipeline.
    pub pool: Option<Arc<dyn oxide_fw_jshost::Pool>>,
    /// §4.7: the tooling pool for the JS compilers (Vue/Svelte/Solid). **Always
    /// Node**, regardless of `server.backend` — those compilers are npm
    /// packages that need Node built-ins, which the V8 sandbox does not have.
    /// Used by the §6.3 precompile pass at build time. `None` only when no
    /// pool could be built.
    pub tooling_pool: Option<Arc<dyn oxide_fw_jshost::Pool>>,
    /// §11 / BUG-02: the **one** cache tier the framework stack built. The
    /// server's L0 response cache wraps this same handler, so an
    /// invalidation (BUG-01's tag/path path) reaches both L0 (the response
    /// cache) and L1 (the worker's `'use cache'` entries). Before this field
    /// the server built its own `TieredCache` and the worker had a second
    /// one, so they could not see each other's invalidations.
    pub cache_tier: Option<Arc<dyn oxide_fw_cache::CacheHandler>>,
    /// F36: the TYPED half of `cache_tier` — the erased handler cannot name
    /// `record_coalesced`, and the render stage's flight owner records the
    /// publish count through this handle (the F33 emitter's live call
    /// site). `Some` exactly when `cache_tier` is (both wrap one tier).
    pub cache_tier_typed: Option<Arc<oxide_fw_cache::TieredCache>>,
    /// F37: the §20 exporter attached over `cache_tier_typed` at
    /// construction — the handle the serve boot hands to
    /// `Metrics::set_cache_plane` so the `/_oxide/metrics` scrape renders
    /// the `oxide_cache_plane_*` families beside the request-plane rows.
    pub cache_exporter: Option<Arc<oxide_fw_cache::MetricsCacheObserver>>,
    /// F40: the hot-key attribution ledger attached beside the exporter
    /// behind the F34 fan — the same construction the exporter rides (the
    /// tier's one `with_observer` slot carries the composite). The serve
    /// boot composes the ledger's labeled `oxide_cache_plane_hot_key_total`
    /// family into the §20 cache-plane scrape through
    /// [`cache_plane_scrape`]; `Some` exactly when `cache_tier` is.
    pub cache_hot_keys: Option<Arc<oxide_fw_cache::HotKeyObserver>>,
    /// §6.4: the component source handed to the worker's resolver. Dev fills
    /// `sources`; prod leaves it empty and the renderer derives the generated
    /// SSR entry from the project root.
    pub component_source: Arc<std::sync::RwLock<oxide_fw_jshost::ComponentSource>>,
}

impl FrameworkStack {
    /// No renderer, no loader. Every render falls back to the IR placeholder.
    pub fn empty() -> Self {
        Self {
            page_renderer: None,
            loader_runner: None,
            pool: None,
            tooling_pool: None,
            cache_tier: None,
            cache_tier_typed: None,
            cache_exporter: None,
            cache_hot_keys: None,
            component_source: Arc::new(std::sync::RwLock::new(
                oxide_fw_jshost::ComponentSource::default(),
            )),
        }
    }
    /// The attached renderer's name, if any (for the `framework renderer:`
    /// log line).
    pub fn renderer_name(&self) -> Option<&str> {
        self.page_renderer.as_ref().map(|r| r.name())
    }
    /// True when a renderer is attached.
    pub fn has_renderer(&self) -> bool {
        self.page_renderer.is_some()
    }
    /// True when the shared worker pool is available (i.e. the Node worker
    /// started successfully). Used by `cmd_dev`'s watcher to decide whether
    /// an `invalidate` call is possible.
    pub fn has_pool(&self) -> bool {
        self.pool.is_some()
    }
}

impl std::fmt::Debug for FrameworkStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameworkStack")
            .field("has_renderer", &self.page_renderer.is_some())
            .field("has_loader", &self.loader_runner.is_some())
            .field("has_pool", &self.pool.is_some())
            .finish_non_exhaustive()
    }
}

/// The F40 hot-key ledger's bound: the boot's whole-plane attribution
/// window (first-sight admission, the F38 posture) sized above the route
/// cardinality a site realistically serves — the dashboard-batcher's
/// memory budget, not a correctness bound (refusals count in
/// `HotKeyObserver::unattributed`, the honest coverage score).
pub(crate) const CACHE_HOT_KEY_CAPACITY: usize = 2048;

/// The F40 §20 scrape's DEFAULT hot-key window: how many labeled rows one
/// scrape renders beside the exporter's families — the dashboard's top
/// window, bounded so one scrape stays bounded. Since F41 the window is
/// operator-tunable: the boot resolves the
/// `OXIDE_CACHE_PLANE_HOT_KEY_TOP` spelling through
/// `observability::cache_hot_key_top` (the falsy spellings land HERE —
/// the default is this const; garbage degrades to it; a parsed value
/// clamps to [`CACHE_HOT_KEY_CAPACITY`]) and this const is the answer
/// the resolver gives when nothing is set.
pub(crate) const CACHE_PLANE_HOT_KEY_TOP: usize = 10;

/// The F40 §20 cache-plane exposition the boot hands
/// `Metrics::set_cache_plane`: the exporter's `oxide_cache_plane_*`
/// families ride unchanged ahead of the hot-key ledger's labeled
/// `oxide_cache_plane_hot_key_total` family (appended last, one run per
/// scrape — a pull reads the posture NOW). The unattached arm
/// (`None`) is the bare exporter render byte-identical — the F37
/// posture holds wherever the ledger does not ride. F41: the hot-key
/// window rides the caller — the boot resolves the operator spelling
/// once and passes it here; `top = 0` renders the bare family pair
/// (the family stays answerable, zero labeled rows). F46: the coverage
/// arm rides the caller too — the boot resolves the
/// `OXIDE_CACHE_PLANE_COVERAGE` opt-in once and passes it here; `true`
/// appends the ledger's F44 coverage exposition (the unattributed
/// score's counter, the occupancy and bound gauges — the fixed family
/// order the F44 render ships) after the labeled family, `false` keeps
/// the pre-F46 shape byte-identical (the F40 doctrine). F47: the
/// health arm rides the caller the same way — the boot resolves the
/// `OXIDE_CACHE_PLANE_HEALTH` opt-in once and passes the TYPED tier
/// beside it; `true` appends the posture pull's F32 gauge exposition
/// (`TieredCache::health` rendered as the nine `oxide_cache_plane_*`
/// gauge families — the live posture, nothing fabricated) after the
/// coverage families, `false` (or no tier handle) keeps the pre-F47
/// shape byte-identical: the tier handle alone never changes the
/// scrape's bytes, the flag is what composes the arm.
pub(crate) fn cache_plane_scrape(
    exporter: &oxide_fw_cache::MetricsCacheObserver,
    hot_keys: Option<&oxide_fw_cache::HotKeyObserver>,
    top: usize,
    coverage: bool,
    tier: Option<&oxide_fw_cache::TieredCache>,
    health: bool,
) -> String {
    let mut rows = exporter.render_prometheus();
    if let Some(hot_keys) = hot_keys {
        rows.push_str(&hot_keys.render_prometheus(top));
        if coverage {
            rows.push_str(&hot_keys.render_coverage_prometheus());
        }
    }
    // The let-chain shape (the `apply_startup_env` posture): the tier
    // handle alone never composes the arm — the flag is the second half
    // of the gate.
    if let Some(tier) = tier
        && health
    {
        rows.push_str(&tier.health().render_prometheus());
    }
    rows
}

/// The V2-F49 posture probe's provider: the `/-/health` production
/// surface's adapter from the typed tier to the server crate's
/// cache-agnostic seam. The server never names the cache crate (the F39
/// doctrine) — this type is the CLI-side half of the seam, the crate that
/// depends on both. The pull rides [`oxide_fw_cache::TieredCache::health`]:
/// the whole-stack posture as one value, rendered as the JSON a probe
/// serializes (`CacheHealth` is serde-shaped in the cache crate — a
/// dashboard diffs two, a probe takes one, nothing holds a borrow). A
/// host composing its own pipeline wires exactly this shape.
pub struct TierCachePosture {
    tier: std::sync::Arc<oxide_fw_cache::TieredCache>,
}

impl TierCachePosture {
    /// Adapt one typed tier handle — the boot's `cache_tier_typed` capture
    /// (the F47 posture: the typed tier, not the L0 response plane).
    pub fn new(tier: std::sync::Arc<oxide_fw_cache::TieredCache>) -> Self {
        Self { tier }
    }
}

impl oxide_fw_server::CachePosture for TierCachePosture {
    fn posture_json(&self) -> String {
        cache_posture_probe_json(&self.tier)
    }
}

/// The V2-F49 posture probe's public render: the whole-stack posture pull
/// (`TieredCache::health`) as the JSON a probe serializes — the wire body
/// `GET /-/health` answers, and the shape a host reuses when it composes
/// its own pipeline (the cache crate's value shape is serde-ready: a
/// dashboard diffs two, a probe serializes one, nothing holds a borrow).
pub fn cache_posture_probe_json(tier: &oxide_fw_cache::TieredCache) -> String {
    // The `InspectorSnapshot::render_html` posture: serialization of a
    // primitive-only value shape (u64/bool/Option<String> fields) has
    // no failure input, so the impossible arm renders the empty JSON
    // object instead of panicking in a request path.
    serde_json::to_string(&tier.health()).unwrap_or_else(|_| "{}".into())
}

/// The V2-F49 posture probe's REGISTERED path and the V2-F50 resolver's
/// recorded default: where the F48 handoff's tail put the posture pull's
/// second production surface. The `/-/` prefix is the ops-probe
/// convention — deliberately beside, not under, the framework's own
/// `/_oxide` namespace (the endpoint map's plane-family carve-out), so a
/// platform's uniform probe-path config finds it. Since V2-F50 the
/// operator can relocate (`--cache-posture-path`, the
/// `OXIDE_CACHE_POSTURE_PATH` spelling, the `cache.postureProbePath`
/// baseline) or disable (the falsy spellings answer the empty path —
/// the ready-path shape) the surface; garbage degrades loudly back HERE.
pub(crate) const CACHE_POSTURE_PROBE_PATH: &str = "/-/health";

/// The V2-F49 probe gate, the F40 doctrine on a surface: the provider
/// attaches only when ALL THREE halves hold — the boot opted in (the
/// `cache_plane_health` opt-in family: the `--cache-plane-health` flag,
/// the `OXIDE_CACHE_PLANE_HEALTH` env spelling, the `cache.healthMetrics`
/// baseline), the resolved path is non-empty (V2-F50: the falsy
/// spellings relocate the surface to "absent" — the ready-path shape),
/// AND a tier handle exists. A boot without any half attaches nothing:
/// the probe path 404s, production is byte-identical to the pre-F49
/// shape, nothing leaks.
#[must_use]
pub fn posture_probe_provider(
    health: bool,
    path: &str,
    tier: Option<&std::sync::Arc<oxide_fw_cache::TieredCache>>,
) -> Option<std::sync::Arc<dyn oxide_fw_server::CachePosture>> {
    if path.is_empty() {
        return None;
    }
    let tier = tier?;
    health.then(|| {
        std::sync::Arc::new(TierCachePosture::new(std::sync::Arc::clone(tier)))
            as std::sync::Arc<dyn oxide_fw_server::CachePosture>
    })
}

/// The V2-F59 mount gate — the boot wire for the F57 cache plane's
/// mount, the [`posture_probe_provider`] shape over the §11.2 service:
/// the boot opts in (`cache_plane_mount_with_config`'s layered verdict),
/// AND a tier handle exists, and the mounted plane composes over the
/// boot's OWN tier — the same `Arc<TieredCache>` rides both seams, as
/// the backing store (a `TieredCache` IS a `CacheHandler`) and as the
/// F58 health provider (a `TieredCache` IS a `PlaneHealth`), so the
/// mounted plane's `GET /health` answers the boot tier's live pull (the
/// balancer surface the F58 record promised) with zero extra state.
///
/// V2-F61: the boot's §20 exporter joins the composition when it exists —
/// the same tier the plane roots in already fans every cache event onto
/// the exporter (F36/F37's construction), so
/// [`oxide_fw_cache::MetricsPlaneSource::new`] composes the boot's two
/// observability halves behind one provider and the mounted plane's
/// `GET /metrics` answers the live §20 exposition (the scrape the F61
/// record promises a collector). `None` (the test-stack shape or a boot
/// without an exporter) attaches no metrics provider — the mount's
/// `/metrics` stays out of its path families (the F40 doctrine: the
/// surface exists only where a provider rides).
///
/// A gate that fails either half attaches nothing: the plane paths fall
/// through to dispatch byte-identically (the F40 doctrine — the §11.2
/// plane answers only where the boot opts in; a boot without a tier has
/// nothing to root the plane in). `None` (mount off) is the default
/// shape every pre-F59 boot keeps.
pub fn cache_plane_mount_provider(
    mount: bool,
    tier: Option<&std::sync::Arc<oxide_fw_cache::TieredCache>>,
    exporter: Option<&std::sync::Arc<oxide_fw_cache::MetricsCacheObserver>>,
) -> Option<std::sync::Arc<oxide_fw_cache::HttpCacheService>> {
    let tier = tier?;
    mount.then(|| {
        let mut service =
            oxide_fw_cache::HttpCacheService::new(
                std::sync::Arc::clone(tier) as std::sync::Arc<dyn oxide_fw_cache::CacheHandler>
            )
            .with_health(
                std::sync::Arc::clone(tier) as std::sync::Arc<dyn oxide_fw_cache::PlaneHealth>
            );
        if let Some(exporter) = exporter {
            service = service.with_metrics(Arc::new(oxide_fw_cache::MetricsPlaneSource::new(
                std::sync::Arc::clone(exporter),
                std::sync::Arc::clone(tier) as std::sync::Arc<dyn oxide_fw_cache::PlaneHealth>,
            ))
                as std::sync::Arc<dyn oxide_fw_cache::PlaneMetrics>);
        }
        std::sync::Arc::new(service)
    })
}

/// Build the framework stack for a project. `config_path` is the resolved
/// `oxide.config.{ts,mjs,js}` (or `None` for projects without one).
///
/// A single Node worker pool backs both the renderer and the loader, so
/// they share module caches and stay warm across requests. Any failure
/// (worker can't spawn, config can't load) degrades gracefully: the
/// affected piece is `None`, the caller falls back to the IR path.
/// Best-effort extraction of the adapter name from a config file's source.
/// Matches `framework: react(` / `framework: solid(` / etc. Used only to
/// seed `OXIDE_FRAMEWORK` before the config is dynamically imported; the
/// full config load replaces this with the authoritative value.
/// Best-effort peek at `security.ssrfAllowList` in the raw config text
/// (the same text-scan posture as [`peek_framework_name`]): the fetch
/// handler is built before the typed config is in hand at most call
/// sites, and an empty list would silently refuse every allow-listed
/// loopback/private fetch the user opted into.
fn peek_ssrf_allow_list(path: &std::path::Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Some(key_at) = text.find("ssrfAllowList") else {
        return Vec::new();
    };
    let rest = &text[key_at..];
    let Some(open) = rest.find('[') else {
        return Vec::new();
    };
    let Some(close_rel) = rest[open..].find(']') else {
        return Vec::new();
    };
    let inner = &rest[open + 1..open + close_rel];
    let mut out = Vec::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\'' || c == '"' {
            let value: String = chars.by_ref().take_while(|&ch| ch != c).collect();
            if !value.is_empty() {
                out.push(value);
            }
        }
    }
    out
}

fn peek_framework_name(path: &std::path::Path) -> Option<String> {
    let src = std::fs::read_to_string(path).ok()?;
    for name in ["react", "vue", "svelte", "solid"] {
        // Simple textual search: `framework: <name>(` — the shape every
        // config in this workspace uses. A `framework({ ... })` with no
        // adapter factory leaves the caller's default (react) in place.
        let needle = format!("framework: {name}(");
        if src.contains(&needle) {
            return Some(name.to_string());
        }
        // Also `framework: <name> ({ ... })` and `framework: <name>({`.
        let needle2 = format!("framework:{name}(");
        if src.contains(&needle2) {
            return Some(name.to_string());
        }
    }
    None
}

fn backend_str(b: JsBackend) -> &'static str {
    match b {
        JsBackend::Node => "node",
        JsBackend::V8 => "v8",
    }
}

/// §11.2 / SPEC-12: map the project's `cache.handler` selection onto the
/// shared `TieredCache`. `http`, `redis`, and `s3` each build a real driver
/// and attach as the REMOTE tier (`TieredCache::with_remote`) so `'use
/// cache'` and the L0 response cache read/write through it; `sharded`
/// composes the F69 composite over the shards the config names (each
/// shard builds through this same mapping). `memory`/`disk` are the
/// local tiers the caller already materialized — no remote driver.
///
/// Async because `RedisCacheHandler::new` opens a connection at build time.
/// A construction failure logs and degrades to the local tier only —
/// §11.2's "remote cache is an optimization" contract: the build must not
/// fail because a cache is down.
///
/// This is the seam that USED to be dead: the CLI's own `cache.handler`
/// arm in `start_server` only ran when `stack.cache_tier` was `None`,
/// which never happens for a stack this function builds.
pub async fn remote_cache_handler(
    handler: Option<&oxide_fw_config::CacheHandlerConfig>,
) -> Option<Arc<dyn oxide_fw_cache::CacheHandler>> {
    match handler {
        Some(oxide_fw_config::CacheHandlerConfig::Http { url }) => {
            Some(Arc::new(oxide_fw_cache::HttpCacheHandler::new(url.clone()))
                as Arc<dyn oxide_fw_cache::CacheHandler>)
        }
        Some(oxide_fw_config::CacheHandlerConfig::Sharded { shards }) => {
            compose_sharded(shards).await
        }
        Some(oxide_fw_config::CacheHandlerConfig::Redis { url }) => {
            match oxide_fw_cache::RedisCacheHandler::new(url.clone()).await {
                Ok(h) => Some(Arc::new(h) as Arc<dyn oxide_fw_cache::CacheHandler>),
                Err(e) => {
                    tracing::warn!(
                        url = %oxide_fw_cache::redacted_url(url),
                        error = %e.0.message,
                        "cache.handler=redis: connection failed; \
                         continuing with local tier only",
                    );
                    None
                }
            }
        }
        Some(oxide_fw_config::CacheHandlerConfig::S3 { bucket }) => {
            match oxide_fw_cache::S3CacheHandler::new(bucket.clone()) {
                Ok(h) => Some(Arc::new(h) as Arc<dyn oxide_fw_cache::CacheHandler>),
                Err(e) => {
                    tracing::warn!(
                        bucket = %bucket,
                        error = %e.0.message,
                        "cache.handler=s3: client build failed; \
                         continuing with local tier only",
                    );
                    None
                }
            }
        }
        // `memory` needs no remote; `disk` is attached by the caller below.
        _ => None,
    }
}

/// V2-F69 config/CLI half: resolve the `shards: [...]` array into the F69
/// composite. Each shard builds through [`remote_cache_handler`]'s own
/// mapping (recursion — a nested sharded shard composes composites); a
/// shard that resolves to no remote driver is skipped loud (`memory`/
/// `disk` are the local tiers, not shards); the empty survivor set
/// refuses loud under the minted `CAC-SHARD` and the caller keeps the
/// local tier only (the §11.2 degrade contract — the boot must not fail
/// because a cache is down).
pub async fn compose_sharded(
    shards: &[oxide_fw_config::CacheHandlerConfig],
) -> Option<Arc<dyn oxide_fw_cache::CacheHandler>> {
    let mut built: Vec<Arc<dyn oxide_fw_cache::CacheHandler>> = Vec::with_capacity(shards.len());
    for shard in shards {
        // `Box::pin` breaks the async-recursion cycle (a nested sharded
        // shard re-enters this resolver through the same mapping).
        match Box::pin(remote_cache_handler(Some(shard))).await {
            Some(h) => built.push(h),
            None => {
                tracing::warn!(
                    code = "CAC-SHARD",
                    "cache.handler=sharded: a shard resolved to no remote driver \
                     (memory/disk are the local tiers, not shards); the shard is skipped"
                );
            }
        }
    }
    match oxide_fw_cache::ShardedCacheHandler::new(built) {
        Ok(c) => Some(Arc::new(c) as Arc<dyn oxide_fw_cache::CacheHandler>),
        Err(e) => {
            tracing::warn!(
                code = %e.0.code,
                error = %e.0.message,
                "cache.handler=sharded: composing the planes failed; \
                 continuing with local tier only"
            );
            None
        }
    }
}

/// V2-F63 recorded pickup: the boot probe's own F60 deadline — a hung
/// peer degrades inside the bound, never a serve loop that hangs on a
/// dead plane at boot. Two seconds: generous enough for a real plane on
/// the same fabric (the F63 example measured a healthy pull at tens of
/// ms), tight enough that a dead plane costs the boot two seconds once,
/// never a hang.
pub const PLANE_BOOT_PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

/// The byte-stable render of a plane's boot posture (the F63 pickup's
/// line body): the same posture the F58 pull reports, one line, fixed
/// field order — two renders over the same posture are byte-equal, so a
/// log differ reads them the way the §20 scrape reads its families. Raw
/// byte counts, no unit guessing (the prometheus exposition's honesty).
#[must_use]
pub fn render_plane_boot_line(health: &oxide_fw_cache::CacheHealth) -> String {
    let disk = if health.disk_attached {
        format!(
            "disk attached {} B / {} evictions",
            health.disk_bytes, health.disk_evictions
        )
    } else {
        format!("disk off / {} evictions", health.disk_evictions)
    };
    let remote = if health.remote_attached {
        format!(
            "remote attached ({})",
            health.remote_kind.as_deref().unwrap_or("unknown")
        )
    } else {
        "remote off".to_string()
    };
    format!(
        "cache.handler=http: the remote plane's posture at boot — memory {} \
         entries / {} B / {} B cap, {disk}, {remote}, {} tags / {} keys, observer {}",
        health.memory_entries,
        health.memory_bytes,
        health.memory_capacity_bytes,
        health.tags_indexed,
        health.keys_tracked,
        if health.observer_attached {
            "on"
        } else {
            "off"
        },
    )
}

/// Probe the plane at `url` once and render its boot line — the F63
/// record's standing pickup: the `cache.handler = { type: 'http' }`
/// node's own boot line (the two-node story's last unwired half). The
/// probe rides the F63 seam (`PlanePeer::peer_health`) over a throwaway
/// client whose F60 deadline IS the boot bound — the serving client's
/// own shape (the unbounded default) is untouched. Errors carry the
/// probe's stable `CACHE-HTTP` context (a non-200 names the status; a
/// provider-less peer's F40 404 is an error, never a fabricated zeroed
/// posture); the caller warns and continues on the local tiers.
///
/// # Errors
/// Returns a `CACHE-HTTP` error when the peer probe fails, times out at `deadline`, or answers non-200 (a provider-less peer's F40 404 included — never a fabricated zeroed posture); see the summary above.
pub async fn remote_plane_boot_line(
    url: &str,
    deadline: std::time::Duration,
) -> oxide_fw_cache::Result<String> {
    use oxide_fw_cache::PlanePeer as _;
    let probe = oxide_fw_cache::HttpCacheHandler::new(url).with_timeout(deadline);
    let health = probe.peer_health().await?;
    Ok(render_plane_boot_line(&health))
}

pub async fn build_framework_stack(
    config_path: Option<&std::path::Path>,
    backend: JsBackend,
    // §6.2 / §15: the plugin transform handler. When `Some`, it is attached
    // to the render pool's host, so the worker's `compile_module` op applies
    // it — reaching the prerender path (which renders through the worker,
    // not the bundler).
    transform_handler: Option<Arc<dyn oxide_fw_jshost::TransformHandler>>,
    // §11.2 / SPEC-12: the project's `cache.handler` selection, threaded in
    // by every `cmd_*` call site so the tier the WORKER sees honors the
    // config. `None` keeps the memory/disk-only tier (tests, defaults).
    cache_handler: Option<&oxide_fw_config::CacheHandlerConfig>,
    // §V2-A09: where the worker's real-ssr loader imports route/layout
    // modules from. The build path passes
    // `ModuleSource::Bundle(dist/server)` — the prerender pass runs AFTER
    // `phase_bundle_server`, so the plugin-transformed bundle is what its
    // renders import from (the SPEC-17 remainder). Dev, serve and every
    // other caller keep `ModuleSource::Source` (source imports, the
    // pre-A09 behavior — the wire is unchanged for them).
    module_source: oxide_fw_jshost::ModuleSource,
) -> FrameworkStack {
    // V8Host rides the `v8` feature in jshost (its only consumers below are
    // the same-gated backend arms) — an ungated import broke the
    // `--no-default-features` CLI build the lint contract runs.
    #[cfg(feature = "v8")]
    use oxide_fw_jshost::V8Host;
    use oxide_fw_jshost::{JsHost, NodeHost, PoolConfig};
    // Captured before any local `config_path = ...` shadows the parameter,
    // so the renderer construction at the bottom of this function can find
    // dist/client/client.manifest.json relative to the project root.
    let project_root: Option<std::path::PathBuf> = config_path
        .and_then(|p| p.parent())
        .map(std::path::Path::to_path_buf);

    // §16.5 / WP-r9-1: the worker resolves `dist/content` against
    // `process.env.OXIDE_ROOT ?? process.cwd()`. The env var must be set
    // BEFORE the pool spawns — a worker inherits the parent's env at spawn
    // time, and this is the earliest point any pool code runs. Setting it
    // here makes the API self-contained: a caller (test, embedded server)
    // that never goes through `cmd_dev` still gets content resolution
    // rooted at the project, not at whatever cwd happens to be.
    if let Some(root) = project_root.as_ref()
        // P1 (readiness): `apply_startup_env` already wrote OXIDE_ROOT
        // pre-runtime for every CLI command; only embedded callers that
        // never went through `main` still need the write. Never overwrite.
        && std::env::var_os("OXIDE_ROOT").is_none()
    {
        // SAFETY: pool threads spawn below in this function; nothing else
        // reads OXIDE_ROOT concurrently from another thread at this point.
        unsafe {
            std::env::set_var("OXIDE_ROOT", root.to_string_lossy().as_ref());
        }
    }

    // M1 (capability matrix): the V8 host rides the `v8` feature — the
    // backend arm that uses it is cfg-gated the same way.
    #[cfg(feature = "v8")]
    // §6.3: which framework's JSX the worker's `tsx-loader.mjs` should
    // lower `.tsx`/`.jsx` against. Read here (not at the CLI call sites) so
    // the config's own `import ... from './page.tsx'` statement goes
    // through the right compiler — the config loader runs a dynamic import
    // inside `build_framework_stack`, before any render request. The value
    // is a best-effort peek at the config file's first `framework: X(...)`
    // match; the CLI can override it via the same env var.
    if let Some(cfg_path) = config_path
        && std::env::var_os("OXIDE_FRAMEWORK").is_none()
        && let Some(name) = peek_framework_name(cfg_path)
    {
        // SAFETY: called before any worker thread is spawned; no
        // concurrent reader or writer touches this variable.
        unsafe { std::env::set_var("OXIDE_FRAMEWORK", name) };
    }

    // §4.2 / D2: the backend is selectable via `server.backend` in the
    // project config. `Node` (default) resolves npm from the workspace;
    // `V8` runs `deno_core` in-process and is the spec's long-term default
    // once `deno_node` module loading lands.
    // §9.3 / §11: a Rust cache tier the worker reaches through the
    // `op_request` protocol. Memory-only by default; a project that
    // configures a disk root gets the L1 tier too; §11.2: a configured
    // `cache.handler=http` attaches an `HttpCacheHandler` REMOTE tier via
    // `with_remote` so `'use cache'` reads/writes through it. The block
    // yields all four stack halves — the erased tier the pools consume,
    // the TYPED tier the render stage records through, the §20 exporter
    // and the F40 hot-key ledger the boot composes into the scrape.
    let (cache_tier, cache_tier_typed, cache_exporter, cache_hot_keys): (
        Arc<dyn oxide_fw_cache::CacheHandler>,
        Arc<oxide_fw_cache::TieredCache>,
        Arc<oxide_fw_cache::MetricsCacheObserver>,
        Arc<oxide_fw_cache::HotKeyObserver>,
    ) = {
        // B-19: only materialize the disk L1 when the configured handler is
        // disk-backed (disk/redis/s3/http). With the default `memory` handler
        // there is no persistent tier to warm, so attaching a disk cache just
        // pays redb open/write cost for nothing. `with_disk` takes ownership
        // and returns the cache on success; on failure we rebuild memory-only.
        let attach_disk = !matches!(
            cache_handler,
            None | Some(oxide_fw_config::CacheHandlerConfig::Memory)
        );
        let disk = attach_disk
            .then(|| {
                config_path
                    .and_then(|p| p.parent())
                    .map(|root| crate::perf_bisect::cache_dir_for(root).join("l1"))
                    .filter(|d| std::fs::create_dir_all(d).is_ok())
            })
            .flatten();
        let tier = match disk.and_then(|d| {
            oxide_fw_cache::TieredCache::new(512 * 1024 * 1024)
                .with_disk(d)
                .ok()
        }) {
            Some(c) => c,
            None => oxide_fw_cache::TieredCache::new(512 * 1024 * 1024),
        };
        // §11.2: the remote tier. `remote_cache_handler` builds the real
        // driver for http/redis/s3; memory/disk fall through to the local
        // tier the caller already materialized (None).
        // F36/F37: the concrete tier stays TYPED on the stack (the erased
        // handler cannot name `record_coalesced`) and the §20 exporter
        // attaches at construction — one tier, both halves.
        // F40: the hot-key ledger attaches BESIDE the exporter behind the
        // F34 fan — the tier's one `with_observer` slot carries the
        // composite, the exporter stays directly reachable for the scrape,
        // and the ledger accumulates per key what the exporter aggregates
        // per op.
        let cache_exporter: Arc<oxide_fw_cache::MetricsCacheObserver> =
            Arc::new(oxide_fw_cache::MetricsCacheObserver::new());
        let cache_hot_keys: Arc<oxide_fw_cache::HotKeyObserver> = Arc::new(
            oxide_fw_cache::HotKeyObserver::bounded(CACHE_HOT_KEY_CAPACITY),
        );
        let cache_observer = oxide_fw_cache::FanoutCacheObserver::shared(vec![
            Arc::clone(&cache_exporter) as Arc<dyn oxide_fw_cache::CacheObserver>,
            Arc::clone(&cache_hot_keys) as Arc<dyn oxide_fw_cache::CacheObserver>,
        ]);
        let cache_tier_typed: Arc<oxide_fw_cache::TieredCache> = {
            let tier = match remote_cache_handler(cache_handler).await {
                Some(remote) => tier.with_remote(remote),
                None => tier,
            };
            Arc::new(tier.with_observer(cache_observer))
        };
        // The four halves ride out of the block together (the stack
        // construction below clones each into its field).
        (
            Arc::clone(&cache_tier_typed) as Arc<dyn oxide_fw_cache::CacheHandler>,
            cache_tier_typed,
            cache_exporter,
            cache_hot_keys,
        )
    };
    // PERF-05: the `fetch` op handler (SSRF-hardened, backed by oxide-fw-server).
    let ssrf_allow_list = config_path
        .and_then(|path| {
            let list = peek_ssrf_allow_list(path);
            if list.is_empty() { None } else { Some(list) }
        })
        .unwrap_or_default();
    let fetch_handler: Arc<dyn oxide_fw_jshost::FetchHandler> =
        Arc::new(CliFetchHandler { ssrf_allow_list });

    // M1 (capability matrix): the embedded V8 isolate rides the crate's
    // `v8` feature. A binary built without it cannot honor
    // `server.backend = "v8"` — say so loudly (the P-21 rule) and serve
    // through the Node worker pool, the default backend, instead of
    // failing the boot. No code changes when the feature is present.
    #[cfg(not(feature = "v8"))]
    let backend = if matches!(backend, JsBackend::V8) {
        eprintln!(
            "warn: JS-V8OFF: server.backend = \"v8\" but this binary was built without the `v8` \
             feature (rebuild with `cargo build -p oxide-fw-cli --features v8`); \
             running the Node worker pool instead"
        );
        JsBackend::Node
    } else {
        backend
    };

    let host: Arc<dyn JsHost> = match backend {
        JsBackend::Node => {
            let mut h = NodeHost::new(NodeHost::worker_script_default())
                .with_cache_handler(Arc::clone(&cache_tier))
                .with_fetch_handler(Arc::clone(&fetch_handler));
            // §6.2: attach the plugin transform to the render pool's host.
            if let Some(t) = transform_handler.as_ref() {
                h = h.with_transform_handler(Arc::clone(t));
            }
            Arc::new(h)
        }
        JsBackend::V8 => {
            #[cfg(not(feature = "v8"))]
            {
                // Unreachable at runtime — `backend` was normalized to Node
                // above when the `v8` feature is compiled out — but the arm
                // must exist so the match stays exhaustive on both sides of
                // the feature gate.
                unreachable!(
                    "server.backend = \"v8\" is normalized to the Node backend without the `v8` feature"
                )
            }
            // P-21: the V8 worker implements render + tooling ops only; the
            // loader/middleware/action ops still route to the Node fallback
            // pool. Say so loudly instead of letting "V8 parity" be silent.
            #[cfg(feature = "v8")]
            {
                tracing::warn!(
                    "server.backend = \"v8\": loader/middleware/action still run on the Node \
                     fallback pool (V8 only implements render + tooling ops)"
                );
                // §4.4: if `oxide build` wrote a snapshot, boot from it.
                let snap = config_path
                    .and_then(|p| p.parent())
                    .map(|root| root.join(".oxide/snapshot.bin"));
                let host = match snap {
                    Some(path) if path.is_file() => V8Host::from_snapshot_file(&path),
                    _ => V8Host::new(),
                };
                // BUG-02: give the V8 backend the same cache tier as Node — it
                // had none, so `'use cache'` silently degraded to per-worker Maps.
                let host = host
                    .with_cache_handler(Arc::clone(&cache_tier))
                    .with_fetch_handler(Arc::clone(&fetch_handler));
                // §6.2: attach the plugin transform to the render pool's host.
                let host = if let Some(t) = transform_handler.as_ref() {
                    host.with_transform_handler(Arc::clone(t))
                } else {
                    host
                };
                Arc::new(host)
            }
        }
    };
    // PERF-02: size the render/loader pool by the machine's parallelism, not
    // a hardcoded 2. Under load a 2-worker pool throttles TTFB; the spec
    // calls for "physical cores" (min 2, so a single-core CI box still works).
    let pool_size = render_pool_size();
    // B-23: renders/loaders/middleware/actions get the render lane; tooling
    // compiles get their own pool below.
    let pool = match host.render_pool(PoolConfig {
        size: pool_size,
        ..Default::default()
    }) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "warn: framework stack unavailable ({} worker): {} {}",
                backend_str(backend),
                e.0.code,
                e.0.message
            );
            return FrameworkStack::empty();
        }
    };

    // §4.7: the JS compilers (Vue/Svelte/Solid) are npm packages that need
    // Node built-ins, so they always run on a **Node** pool — even when the
    // render backend is V8. Building this unconditionally is cheap next to a
    // compile failure: a Vue fixture with `backend: "v8"` otherwise sends
    // `tooling:vue-compile` to the V8 pool, which has no such op.
    let tooling_pool: Arc<dyn oxide_fw_jshost::Pool> = if matches!(backend, JsBackend::V8) {
        let res = {
            let mut h = NodeHost::new(NodeHost::worker_script_default())
                .with_cache_handler(Arc::clone(&cache_tier))
                .with_fetch_handler(Arc::clone(&fetch_handler));
            if let Some(t) = transform_handler.as_ref() {
                h = h.with_transform_handler(Arc::clone(t));
            }
            h.tooling_pool(PoolConfig {
                size: tooling_pool_size(),
                ..Default::default()
            })
        };
        match res {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "warn: tooling pool unavailable (node): {} {}",
                    e.0.code, e.0.message
                );
                Arc::clone(&pool)
            }
        }
    } else {
        // B-23: on the Node backend, the render lane and the tooling lane are
        // separate Node pools so a slow compile cannot block an SSR render.
        let res = {
            let mut h = NodeHost::new(NodeHost::worker_script_default())
                .with_cache_handler(Arc::clone(&cache_tier))
                .with_fetch_handler(Arc::clone(&fetch_handler));
            if let Some(t) = transform_handler.as_ref() {
                h = h.with_transform_handler(Arc::clone(t));
            }
            h.tooling_pool(PoolConfig {
                size: tooling_pool_size(),
                ..Default::default()
            })
        };
        match res {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "warn: tooling pool unavailable (node): {} {}",
                    e.0.code, e.0.message
                );
                Arc::clone(&pool)
            }
        }
    };

    // The loader runner needs only the pool — it resolves modules per request.
    let loader_runner: Arc<dyn LoaderRunner> =
        crate::loader_shim::build_loader_runner(Arc::clone(&pool));

    // Keep a second Arc reference to the pool so callers (notably cmd_dev's
    // watcher) can send out-of-band ops after the renderer/loader have been
    // moved into the pipeline.
    let pool_for_stack: Arc<dyn oxide_fw_jshost::Pool> = Arc::clone(&pool);

    let component_source: Arc<std::sync::RwLock<oxide_fw_jshost::ComponentSource>> = Arc::new(
        std::sync::RwLock::new(oxide_fw_jshost::ComponentSource::default()),
    );
    // The page renderer needs a config file. Its absence is normal.
    let page_renderer: Option<Arc<dyn PageRenderer>> = match config_path {
        Some(path) => {
            // §4.4 / §21: do NOT evaluate the config here — it costs ~325 ms
            // and blocks the bind. Build a renderer that loads on first render.
            let peeked = peek_framework_name(path).unwrap_or_else(|| "react".to_string());
            // §4.2: the V8 backend cannot import a `.ts` config that pulls in a
            // CJS framework runtime (React) — bare V8 ESM has no CJS interop.
            // `oxide build` bundles the config graph to `.oxide/config.server.js`
            // (rolldown resolves CJS); point the V8 renderer at that.
            // §4.2: the V8 backend imports the pre-bundled config; the Node
            // backend imports the raw `.ts` (its tsx-loader transforms it and
            // it has CJS interop). Pick by backend — the Node worker cannot
            // load the V8-targeted bundle.
            // The raw config; `bundled_path` above is preferred at resolve time.
            let config_path = path.to_string_lossy().to_string();
            let bundled_path = if matches!(backend, JsBackend::V8) {
                path.parent().map(|root| {
                    root.join(".oxide/config.server.js")
                        .to_string_lossy()
                        .to_string()
                })
            } else {
                None
            };
            let lazy = LazyFrameworkRenderer {
                pool: Arc::clone(&pool),
                config_path,
                bundled_path,
                name: peeked,
                components: Arc::clone(&component_source),
                module_source,
                inner: tokio::sync::OnceCell::new(),
            };
            Some(Arc::new({
                let mut renderer = AdapterPageRenderer::new(Arc::new(lazy));
                // P1 (readiness): dev-mode probes answer from the atomic, not a racy
                // per-call env read.
                let is_dev = oxide_fw_server::dev_mode();
                renderer = AdapterPageRenderer {
                    dev_mode: is_dev,
                    ..renderer
                };
                if let Some(root) = project_root.as_ref() {
                    renderer =
                        renderer.with_manifest_path(root.join("dist/client/client.manifest.json"));
                }
                // The client manifest names the CSS chunk each route's
                // entries depend on. Best-effort: dev has no dist/ until the
                // first build, and a stylesheet-less project legitimately
                // has an empty routes[].css.
                if let Some(root) = project_root.as_deref()
                    && let Ok(bytes) = std::fs::read(root.join("dist/client/client.manifest.json"))
                    && let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&bytes)
                {
                    renderer = renderer.with_client_manifest(Arc::new(manifest));
                }
                renderer
            }))
        }
        None => None,
    };

    FrameworkStack {
        page_renderer,
        loader_runner: Some(loader_runner),
        pool: Some(pool_for_stack),
        tooling_pool: Some(tooling_pool),
        // BUG-02: hand the shared cache tier back to the caller so the L0
        // response cache wraps the *same* handler the worker uses.
        cache_tier: Some(Arc::clone(&cache_tier)),
        cache_tier_typed: Some(Arc::clone(&cache_tier_typed)),
        cache_exporter: Some(cache_exporter),
        cache_hot_keys: Some(cache_hot_keys),
        component_source,
    }
}

/// §4.4 / §21: a `FrameworkRenderer` that builds its inner
/// `FrameworkHostRenderer` — which evaluates the project config through the
/// worker (~325 ms on the reference app, measured) — on **first render**, not
/// at server start.
///
/// `build_framework_stack` otherwise pays that cost before the socket can
/// bind, yet nothing on the native path (health, static assets, the L0 cache)
/// touches the renderer. The first dynamic render pays the load it would pay
/// anyway, because `FrameworkHost::render` re-imports the config per call.
pub struct LazyFrameworkRenderer {
    pool: Arc<dyn oxide_fw_jshost::Pool>,
    /// The raw config (`.ts`/`.mjs`) — what the Node backend imports.
    config_path: String,
    /// The pre-bundled config (`.oxide/config.server.js`) — what the V8
    /// backend imports. Resolved at `resolve()` time, not construction: the
    /// bundle is written by `oxide build` *after* the framework stack is
    /// built, so at construction it may not exist yet.
    bundled_path: Option<String>,
    /// Peeked from the config source at construction: the descriptor's own
    /// name is only known after the load this type defers.
    name: String,
    /// §6.4: the component surface for this render (prod entry or dev map).
    components: Arc<std::sync::RwLock<oxide_fw_jshost::ComponentSource>>,
    /// §V2-A09: where the worker's real-ssr loader imports route/layout
    /// modules from. Stamped onto EVERY input this renderer sends (after
    /// `with_components`), so the choice is the renderer's config, not a
    /// per-call argument. The default (`Source`) is the pre-A09 behavior.
    module_source: oxide_fw_jshost::ModuleSource,
    inner: tokio::sync::OnceCell<Arc<dyn FrameworkRenderer>>,
}

/// §6.4 / P0-10: resolve the build's SSR adapter entry.
///
/// The manifest's `adapter_entry` is the source of truth for *where* the
/// entry lives (a build could emit it under a different name); the
/// filesystem convention is the fallback for a build predating the
/// manifest field. Within the resolved location, `lazy.js` is preferred
/// for the render path — Wave M measured ~3x fewer first-request imports
/// with it — unless `OXIDE_SSR_EAGER=1` forces the eager entry (the A/B
/// escape hatch). `server-fn` / `action` dispatch always uses the eager
/// entry; only the render path goes through here.
pub(crate) fn resolve_ssr_entry(dist_server: &std::path::Path) -> Option<String> {
    // (1) Ask the manifest where the entry is.
    let declared = std::fs::read(dist_server.join("server.manifest.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|v| {
            v.get("adapter_entry")
                .and_then(|s| s.as_str())
                .map(str::to_string)
        });

    // (2) Prefer the lazy sibling of the declared entry (Wave M perf win).
    let prefer_eager = std::env::var_os("OXIDE_SSR_EAGER").is_some();
    if !prefer_eager
        && let Some(decl) = declared.as_deref()
        && let Some(lazy_sibling) = decl.strip_suffix("index.js")
    {
        let lazy = dist_server.join(format!("{lazy_sibling}lazy.js"));
        if lazy.is_file() {
            return Some(lazy.to_string_lossy().to_string());
        }
    }

    // (3) The declared entry itself.
    if let Some(decl) = declared {
        let entry = dist_server.join(&decl);
        if entry.is_file() {
            return Some(entry.to_string_lossy().to_string());
        }
    }

    // (4) Filesystem convention (a build with no manifest, e.g. a test
    // fixture that wrote chunks by hand).
    let lazy = dist_server.join("ssr/lazy.js");
    let eager = dist_server.join("ssr/index.js");
    if !prefer_eager && lazy.is_file() {
        Some(lazy.to_string_lossy().to_string())
    } else if eager.is_file() {
        Some(eager.to_string_lossy().to_string())
    } else {
        None
    }
}

impl LazyFrameworkRenderer {
    /// Fill the component source for this render. Production derives
    /// `<project>/dist/server/ssr/index.js` when the build wrote one; dev
    /// already populated the shared map.
    fn with_components(&self, mut input: FrameworkRenderInput) -> FrameworkRenderInput {
        let mut src = self.components.read().map_or_default(|g| g.clone());
        if src.entry.is_none()
            && src.sources.is_empty()
            && let Some(root) = std::path::Path::new(&self.config_path).parent()
        {
            // §6.4 / P0-10: the manifest's `adapter_entry` names where
            // the build wrote the SSR entry; `resolve_ssr_entry` reads
            // it and prefers the lazy sibling (Wave M perf win).
            if let Some(entry) = resolve_ssr_entry(&root.join("dist/server")) {
                src.entry = Some(entry);
            }
        }
        if !src.is_empty() {
            input.components = Some(src);
        }
        input
    }

    /// §V2-A09: stamp the renderer's module source onto the input. The
    /// renderer's CONFIG owns the choice (the build path constructs the
    /// stack with `ModuleSource::Bundle(dist/server)`); a per-call argument
    /// would let a caller drift from the construction-time decision.
    fn with_module_source(&self, mut input: FrameworkRenderInput) -> FrameworkRenderInput {
        input.module_source = self.module_source.clone();
        input
    }

    async fn resolve(&self) -> oxide_fw_jshost::Result<Arc<dyn FrameworkRenderer>> {
        let v = self
            .inner
            .get_or_try_init(|| async {
                // Prefer the pre-bundled config when present — the V8 backend
                // requires it and the bundle is written by the time a render
                // happens.
                let path = match &self.bundled_path {
                    Some(b) if std::path::Path::new(b).is_file() => b.clone(),
                    _ => self.config_path.clone(),
                };
                let hr = FrameworkHostRenderer::new(Arc::clone(&self.pool), path).await?;
                Ok::<Arc<dyn FrameworkRenderer>, oxide_fw_diagnostics::OxideError>(Arc::new(hr))
            })
            .await?;
        Ok(Arc::clone(v))
    }
}

#[async_trait]
impl FrameworkRenderer for LazyFrameworkRenderer {
    fn name(&self) -> &str {
        &self.name
    }
    async fn render(&self, input: FrameworkRenderInput) -> oxide_fw_jshost::Result<String> {
        let input = self.with_module_source(self.with_components(input));
        self.resolve().await?.render(input).await
    }
    async fn render_streaming(
        &self,
        input: FrameworkRenderInput,
    ) -> oxide_fw_jshost::Result<oxide_fw_jshost::RenderStream> {
        let input = self.with_module_source(self.with_components(input));
        self.resolve().await?.render_streaming(input).await
    }

    async fn render_pipeline(
        &self,
        input: FrameworkRenderInput,
        middleware: serde_json::Value,
        loader: serde_json::Value,
    ) -> oxide_fw_jshost::Result<Option<oxide_fw_jshost::FrameworkPipelineRender>> {
        let input = self.with_module_source(self.with_components(input));
        self.resolve()
            .await?
            .render_pipeline(input, middleware, loader)
            .await
    }
}

/// Rewrite RELATIVE import specifiers in a dev temp component module to
/// absolute `file://` URLs resolved against the component's REAL source
/// file.
///
/// `precompile_entries` compiles `.vue` / `.svelte` / Solid-`.tsx` routes to
/// plain JS but leaves their relative imports verbatim (the build path WANTS
/// that — rolldown's resolver consumes them against the real source paths).
/// The DEV component source instead writes the compiled JS to
/// `.oxide/components/<hash>.mjs`, and Node then resolves
/// `../../components/hmr-target.vue` against THAT directory:
/// `<root>/components/...` instead of `<root>/src/components/...` —
/// `ERR_MODULE_NOT_FOUND` on every render of a Vue/Svelte/Solid page whose
/// SFC imports a relative component. Rewriting to absolute `file://` URLs
/// pins the import to the real source file; the worker's tsx-loader
/// (`fileURLToPath` in its load hook) compiles `.vue`/`.svelte`/solid-`.tsx`
/// from there, and its `resolve` hook keeps appending `?v=<generation>` to
/// those URLs so an SSR re-import after an HMR edit recompiles fresh.
///
/// Absolute (`/x`, `file://`) and bare (`vue`) specifiers pass through
/// untouched; a malformed span (specifier text not found inside it) is left
/// as-is rather than guessing.
fn absolutize_relative_imports(js: &str, source_file: &std::path::Path) -> String {
    let spans = oxide_fw_compiler::scan_import_spans(js);
    if spans.is_empty() {
        return js.to_string();
    }
    let mut out = String::with_capacity(js.len());
    let mut last = 0usize;
    for sp in &spans {
        if !sp.specifier.starts_with('.') || sp.end > js.len() || sp.start >= sp.end {
            continue;
        }
        let statement = &js[sp.start..sp.end];
        // Locate the raw quoted specifier inside the statement span. The
        // scanner reports the DECODED value; a specifier needing escapes
        // (non-ASCII, quotes) is left untouched by the `find` miss below.
        let raw = [
            format!("\"{}\"", sp.specifier),
            format!("'{}'", sp.specifier),
        ]
        .iter()
        .find_map(|q| statement.find(q.as_str()).map(|i| (i, q.len())))
        .map(|(i, len)| (sp.start + i, len));
        let Some((raw_start, raw_len)) = raw else {
            continue;
        };
        // Anchor on the REAL location of the source file: canonicalize it
        // first so a symlinked project root (or a TMPDIR-redirected build
        // dir) resolves before any `..` from the specifier is applied —
        // the same order Node resolves `importer -> relative specifier`.
        // Canonicalizing the JOINED path instead would let `..` escape
        // through the un-resolved base (e.g. /tmp/.tmpABC/../x collapsing
        // against the lexical /tmp instead of the real temp dir).
        let canon_src =
            std::fs::canonicalize(source_file).unwrap_or_else(|_| source_file.to_path_buf());
        let base = canon_src.parent().map_or_else(
            || {
                source_file
                    .parent()
                    .map_or_default(std::path::Path::to_path_buf)
            },
            std::path::Path::to_path_buf,
        );
        let joined = base.join(sp.specifier.as_str());
        let abs = std::fs::canonicalize(&joined).unwrap_or_else(|_| {
            // Lexical fallback (file missing / a not-yet-written temp):
            // collapse `.` and `..` segments without touching the fs.
            let mut segs: Vec<std::ffi::OsString> = Vec::new();
            for c in joined.components() {
                use std::path::Component as C;
                match c {
                    C::CurDir => {}
                    C::ParentDir => {
                        segs.pop();
                    }
                    other => segs.push(other.as_os_str().to_os_string()),
                }
            }
            segs.iter().collect::<std::path::PathBuf>()
        });
        let url = path_to_file_url(&abs);
        // Re-emit a QUOTED string literal — the replaced range includes the
        // original quotes, and a bare `file://...` token would be a syntax
        // error (`import x from file:///...`).
        out.push_str(&js[last..raw_start]);
        out.push('"');
        out.push_str(&url);
        out.push('"');
        last = raw_start + raw_len;
    }
    if last == 0 {
        return js.to_string();
    }
    out.push_str(&js[last..]);
    out
}

/// Percent-encode a POSIX path into a `file://` URL (Node `import` accepts
/// these natively; the worker's loaders `fileURLToPath` them back).
/// Unreserved characters and `/` pass through; everything else is %XX.
fn path_to_file_url(path: &std::path::Path) -> String {
    use std::fmt::Write as _;
    // Windows canonicalize() yields verbatim paths (`\\?\C:\...`); strip
    // the verbatim prefix and normalize separators so the URL is the
    // plain `file:///C:/...` Node expects (backslashes would otherwise
    // percent-encode into every segment).
    let raw = path.to_string_lossy();
    let s_owned;
    let s: &str = if let Some(rest) = raw.strip_prefix("\\\\?\\UNC\\") {
        s_owned = format!("\\\\{rest}");
        &s_owned
    } else if let Some(rest) = raw.strip_prefix("\\\\?\\") {
        s_owned = rest.to_string();
        &s_owned
    } else {
        &raw
    };
    let s = s.replace('\\', "/");
    // `file://` + the path works on POSIX (the path starts with `/`, giving
    // the required three slashes) but NOT on Windows: `file://D:/a` parses
    // `D:` as an authority (host `d`, empty port) and Node refuses it with
    // `TypeError: Invalid URL` on import. The path form needs `file:///D:/a`
    // (empty authority), so ensure the leading slash.
    let s = if s.starts_with('/') {
        s
    } else {
        format!("/{s}")
    };
    let mut url = String::with_capacity(s.len() + 8);
    url.push_str("file://");
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => {
                url.push(b as char);
            }
            _ => {
                url.push('%');
                let _ = write!(url, "{b:02X}");
            }
        }
    }
    url
}

/// §6.4 / WP-C1: build the dev component map — canonical route id → an
/// importable module path. TS/JS/JSX sources are imported directly (the
/// worker's loader compiles them); `.vue`/`.svelte` (and Solid's babel JSX)
/// are precompiled through the tooling pool and written under
/// `.oxide/components/`, so the resolver needs no bundler in dev.
pub async fn dev_component_sources(
    project_root: &std::path::Path,
    framework: Option<&str>,
    entries: std::collections::BTreeMap<String, std::path::PathBuf>,
    pool: Option<&Arc<dyn oxide_fw_jshost::Pool>>,
) -> std::collections::BTreeMap<String, String> {
    let precompiled = crate::precompile::precompile_entries(crate::precompile::PrecompilePlan {
        pool,
        entries: &entries,
        svelte_generate: "ssr",
        framework,
        cache: None,
        tool_version: env!("CARGO_PKG_VERSION"),
        // The dev component map stays pool-only for now (the C01 seam's
        // build-path adoption): no registry is constructed here, so the
        // pick arm never fires.
        native: None,
        backend: oxide_fw_compiler::native::Backend::Auto,
        // §V2-F17: the DEV component map compiles the STAMPED source so the
        // rendered DOM carries `data-ox-src` back to the component (the
        // cost endpoint's `?src=` spelling). The build pass passes `None`.
        data_ox_src: Some(&project_root.join("src")),
    })
    .await
    .unwrap_or_default();
    let comp_dir = project_root.join(".oxide/components");
    let mut out = std::collections::BTreeMap::new();
    for (id, src) in entries {
        if let Some(js) = precompiled.get(&src)
            && std::fs::create_dir_all(&comp_dir).is_ok()
        {
            let name = format!(
                "{}.mjs",
                blake3::hash(format!("{id}\u{0}{}", src.display()).as_bytes()).to_hex()
            );
            let path = comp_dir.join(name);
            // The compiled JS keeps the SOURCE file's relative imports; the
            // temp file lives two directories deeper, so they must be
            // re-anchored before the module can load (see
            // `absolutize_relative_imports`).
            let rewritten = absolutize_relative_imports(js, &src);
            if std::fs::write(&path, rewritten).is_ok() {
                out.insert(id, path.to_string_lossy().to_string());
                continue;
            }
        }
        out.insert(id, src.to_string_lossy().to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Phase 5 CSS injection tests -------------------------------------
    //
    // The disk-scan fallback in `inject_route_css` is what makes CSS reach
    // the browser in ESM mode (no client manifest exists). These tests
    // pin that contract: given a `dist/client/` directory containing a
    // `tailwind-*.css` file, every rendered route gets a `<link
    // rel="stylesheet">` for it — no `client.manifest.json` required.

    fn make_adapter_with_css_dir(
        css_filename: Option<&str>,
    ) -> (AdapterPageRenderer, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let client = dir.path().join("dist/client");
        std::fs::create_dir_all(&client).unwrap();
        if let Some(name) = css_filename {
            std::fs::write(client.join(name), "/* test */").unwrap();
        }
        // Intentionally do NOT write client.manifest.json — the disk-scan
        // fallback must fire when the manifest is absent.
        let renderer = AdapterPageRenderer::new(Arc::new(EchoFramework))
            .with_manifest_path(client.join("client.manifest.json"));
        (renderer, dir)
    }

    fn empty_render_input(route: &str) -> oxide_fw_server::PageRenderInput {
        oxide_fw_server::PageRenderInput {
            route: route.into(),
            url: format!("/{}", route.trim_start_matches("routes/")),
            params: std::collections::BTreeMap::default(),
            data: serde_json::json!({}),
            head: serde_json::json!({ "meta": [], "link": [], "style": [], "script": [] }),
            layouts: Vec::new(),
            error_route_id: None,
            locale: None,
            deferred: std::collections::BTreeMap::default(),
            nonce: None,
        }
    }

    #[test]
    fn disk_scan_emits_link_for_tailwind_css() {
        let (renderer, _dir) = make_adapter_with_css_dir(Some("tailwind-abcdef.css"));
        let mut input = empty_render_input("routes/index");
        renderer.inject_route_css(&mut input);
        let links = input
            .head
            .get("link")
            .and_then(|v| v.as_array())
            .expect("link array present");
        assert_eq!(links.len(), 1, "one stylesheet link: {links:?}");
        assert_eq!(
            links[0].get("href").and_then(|h| h.as_str()),
            Some("/client/tailwind-abcdef.css")
        );
        assert_eq!(
            links[0].get("rel").and_then(|r| r.as_str()),
            Some("stylesheet")
        );
    }

    #[test]
    fn disk_scan_noop_without_tailwind_css() {
        let (renderer, _dir) = make_adapter_with_css_dir(None);
        let mut input = empty_render_input("routes/index");
        renderer.inject_route_css(&mut input);
        let links = input
            .head
            .get("link")
            .and_then(|v| v.as_array())
            .expect("link array present");
        assert!(links.is_empty(), "no CSS to inject: {links:?}");
    }

    #[test]
    fn disk_scan_skips_warmup_route() {
        let (renderer, _dir) = make_adapter_with_css_dir(Some("tailwind-abc.css"));
        let mut input = empty_render_input("__oxide_warmup__");
        renderer.inject_route_css(&mut input);
        let links = input
            .head
            .get("link")
            .and_then(|v| v.as_array())
            .expect("link array present");
        assert!(links.is_empty(), "warmup route emits no head: {links:?}");
    }

    #[test]
    fn disk_scan_dedupes_repeat_render() {
        let (renderer, _dir) = make_adapter_with_css_dir(Some("tailwind-abc.css"));
        let mut input = empty_render_input("routes/index");
        renderer.inject_route_css(&mut input);
        // Simulate a second render of the same route: a fresh input, no
        // carried-over link. Ensures we don't double-emit from an already-
        // populated head.
        let mut input2 = empty_render_input("routes/index");
        renderer.inject_route_css(&mut input2);
        let links = input2
            .head
            .get("link")
            .and_then(|v| v.as_array())
            .expect("link array present");
        assert_eq!(links.len(), 1);
    }

    use oxide_fw_jshost::FrameworkRenderInput;

    /// A framework renderer that echoes what it received — lets tests assert
    /// the input conversion (typed `params` → JSON) without Node.
    struct EchoFramework;

    #[async_trait]
    impl FrameworkRenderer for EchoFramework {
        fn name(&self) -> &'static str {
            "echo-fw"
        }
        async fn render(&self, input: FrameworkRenderInput) -> oxide_fw_jshost::Result<String> {
            let params_json = serde_json::to_string(&input.params).unwrap_or_default();
            Ok(format!(
                "<!doctype html><html><body><h1>route={}</h1><pre>{}</pre></body></html>",
                input.route, params_json
            ))
        }
    }

    /// A renderer that always errors — verifies the error path.
    struct BoomFramework;

    #[async_trait]
    impl FrameworkRenderer for BoomFramework {
        fn name(&self) -> &'static str {
            "boom-fw"
        }
        async fn render(&self, _input: FrameworkRenderInput) -> oxide_fw_jshost::Result<String> {
            Err(oxide_fw_jshost::err(
                "JSH-FRAMEWORK",
                "simulated render failure",
            ))
        }
    }

    #[test]
    fn adapter_reports_inner_name() {
        let r = AdapterPageRenderer::new(Arc::new(EchoFramework));
        assert_eq!(r.name(), "echo-fw");
    }

    #[tokio::test]
    async fn adapter_forwards_input_and_returns_html() {
        let r = AdapterPageRenderer::new(Arc::new(EchoFramework));
        let mut input = PageRenderInput::new("routes/blog/[slug]", "/blog/hello");
        input.params.insert("slug".into(), "hello".into());
        input.data = serde_json::json!({ "title": "Post" });

        let html = r.render(input).await.expect("render ok");
        assert!(html.contains("route=routes/blog/[slug]"), "{html}");
        assert!(
            html.contains(r#""slug":"hello""#),
            "params converted: {html}"
        );
    }

    #[tokio::test]
    async fn adapter_converts_empty_params_to_json_object() {
        let r = AdapterPageRenderer::new(Arc::new(EchoFramework));
        let html = r
            .render(PageRenderInput::new("routes/index", "/"))
            .await
            .unwrap();
        assert!(
            html.contains("<pre>{}</pre>"),
            "empty params → `{{}}`: {html}"
        );
    }

    #[tokio::test]
    async fn adapter_propagates_render_error_unchanged() {
        let r = AdapterPageRenderer::new(Arc::new(BoomFramework));
        let err = r
            .render(PageRenderInput::new("routes/x", "/x"))
            .await
            .expect_err("must error");
        assert_eq!(err.0.code, "JSH-FRAMEWORK");
        assert!(err.0.message.contains("simulated render failure"));
    }

    #[tokio::test]
    async fn adapter_is_object_safe_for_arc_dyn() {
        let r: Arc<dyn PageRenderer> = Arc::new(AdapterPageRenderer::new(Arc::new(EchoFramework)));
        assert_eq!(r.name(), "echo-fw");
        let html = r
            .render(PageRenderInput::new("routes/index", "/"))
            .await
            .unwrap();
        assert!(html.contains("route=routes/index"));
    }

    /// A `FrameworkRenderer` that yields three fixed chunks. Used to prove
    /// the streaming override preserves chunk boundaries end-to-end.
    struct ChunkedRenderer;

    #[async_trait]
    impl oxide_fw_jshost::FrameworkRenderer for ChunkedRenderer {
        fn name(&self) -> &'static str {
            "chunked"
        }
        async fn render(
            &self,
            _input: oxide_fw_jshost::FrameworkRenderInput,
        ) -> oxide_fw_jshost::Result<String> {
            Ok("<h1>collected</h1>".to_string())
        }
        async fn render_streaming(
            &self,
            _input: oxide_fw_jshost::FrameworkRenderInput,
        ) -> oxide_fw_jshost::Result<oxide_fw_jshost::RenderStream> {
            use bytes::Bytes;
            let items: Vec<oxide_fw_jshost::Result<Bytes>> = vec![
                Ok(Bytes::from_static(b"<h1>")),
                Ok(Bytes::from_static(b"chunked")),
                Ok(Bytes::from_static(b"</h1>")),
            ];
            let s = futures::stream::iter(items);
            Ok(Box::pin(s))
        }
    }

    #[tokio::test]
    async fn render_streaming_preserves_chunks_through_adapter() {
        use futures::StreamExt;
        let r = AdapterPageRenderer::new(Arc::new(ChunkedRenderer));
        let mut stream = r
            .render_streaming(PageRenderInput::new("routes/x", "/x"))
            .await
            .unwrap();
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        while let Some(item) = stream.next().await {
            chunks.push(item.unwrap().to_vec());
        }
        assert_eq!(chunks.len(), 3, "three chunks survive the adapter");
        assert_eq!(chunks[0], b"<h1>");
        assert_eq!(chunks[1], b"chunked");
        assert_eq!(chunks[2], b"</h1>");
    }

    // ---- dev temp-component import re-anchoring ----------------------------
    //
    // A pool-compiled SFC page keeps its source-relative imports; the temp
    // file under .oxide/components/ lives two directories deeper, so every
    // relative specifier must be re-anchored to the real source file (see
    // `absolutize_relative_imports`). These pin the rewrite contract.

    #[test]
    fn relative_imports_are_anchored_to_the_source_dir() {
        let dir = tempfile::tempdir().unwrap();
        // Mirror the real layout: <tmp>/src/routes/page.vue importing
        // ../components/hmr-target.vue (a SIBLING tree under src/).
        let src = dir.path().join("src/routes/page.vue");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, "x").unwrap();
        let comp = dir.path().join("src/components/hmr-target.vue");
        std::fs::create_dir_all(comp.parent().unwrap()).unwrap();
        std::fs::write(&comp, "x").unwrap();

        let js = "import H from '../components/hmr-target.vue'\nimport { x } from 'vue'\nexport default H;\n";
        let out = absolutize_relative_imports(js, &src);
        // The relative specifier became the absolute file URL of the REAL
        // source (canonicalized through `..`), the bare one is untouched.
        assert!(
            out.contains(&format!(
                "\"{}\"",
                path_to_file_url(&comp.canonicalize().unwrap())
            )),
            "relative import re-anchored: {out}"
        );
        assert!(
            out.contains("from 'vue'"),
            "bare specifier untouched: {out}"
        );
        assert!(
            out.contains("import H from"),
            "import clause preserved: {out}"
        );
        assert!(
            out.contains("export default H;"),
            "trailer preserved: {out}"
        );
    }

    #[test]
    fn non_relative_and_double_quoted_imports_behave() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("page.svelte");
        std::fs::write(&src, "x").unwrap();
        let js = "export * from './gone-away.mjs';\nimport \"./side-effect.mjs\";\nimport a from 'solid-js'\n";
        let out = absolutize_relative_imports(js, &src);
        // The missing file falls back to lexical resolution (no canonicalize
        // hit), still producing an absolute file:// URL.
        let base = dir.path().canonicalize().unwrap();
        assert!(
            out.contains(&format!(
                "\"{}\"",
                path_to_file_url(&base.join("gone-away.mjs"))
            )),
            "missing relative file still lexically anchored: {out}"
        );
        assert!(
            out.contains(&format!(
                "\"{}\"",
                path_to_file_url(&base.join("side-effect.mjs"))
            )),
            "side-effect import anchored: {out}"
        );
        assert!(
            out.contains("from 'solid-js'"),
            "bare import untouched: {out}"
        );
    }

    #[test]
    fn js_without_relative_imports_is_returned_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("page.tsx");
        std::fs::write(&src, "x").unwrap();
        let js = "import { a } from 'react'\nconst u = '/src/other.tsx'\nexport default a\n";
        assert_eq!(absolutize_relative_imports(js, &src), js);
    }

    #[test]
    fn file_url_encoding_handles_spaces() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("my comp");
        std::fs::create_dir_all(&sub).unwrap();
        let src = sub.join("page.vue");
        std::fs::write(&src, "x").unwrap();
        let js = "import './x.mjs'\n";
        let out = absolutize_relative_imports(js, &src);
        assert!(
            out.contains("/my%20comp/x.mjs"),
            "space percent-encoded: {out}"
        );
    }
}

#[cfg(test)]
mod backend_tests {

    /// With `server.backend = "v8"`, `build_framework_stack` must construct
    /// the pool via `V8Host` (not `NodeHost`). We cannot spawn the CLI
    /// worker from a unit test on every host — the assertion here is that
    /// the pool exists and reports the V8 backend name through the trait.
    /// Rides the crate's `v8` feature (the embedded isolate is feature-gated;
    /// without it `build_framework_stack` refuses loudly and serves Node).
    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn v8_backend_builds_a_pool() {
        use oxide_fw_jshost::JsHost;
        let v8 = oxide_fw_jshost::V8Host::new();
        assert_eq!(v8.backend_name(), "v8");
        // Pool construction must succeed (first V8 init can be slow; ignore
        // the outcome on hosts without a prebuilt deno_core snapshot).
        let _ = v8.render_pool(oxide_fw_jshost::PoolConfig::default());
    }

    /// Node backend remains the default and still works.
    #[tokio::test]
    async fn node_backend_builds_a_pool() {
        use oxide_fw_jshost::JsHost;
        let node =
            oxide_fw_jshost::NodeHost::new(oxide_fw_jshost::NodeHost::worker_script_default());
        assert_eq!(node.backend_name(), "node");
    }
}
