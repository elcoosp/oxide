//! `stage_pipeline` — the fused SSR fast path: middleware → loaders → render
//! in ONE worker call.
//!
//! Runs right after `stage_route` and stands in for the staged middleware,
//! loader and render worker calls when every stage applies to a fresh page
//! request (GET, matched page route with a server module, no experiment,
//! action, data-route, endpoint, recording or L0-cacheable route). On any
//! other shape — or when the renderer/backend does not implement the fused
//! op — the stage returns `Continue` and the staged path runs unchanged.
//!
//! The worker reports the same envelopes the three staged ops return; the
//! middleware verdict is applied here (response, rewrite, locals fold) and
//! the loader outcome, render stream and deferred-settle receiver are handed
//! to `stage_loaders` / `stage_render` through the prefetch fields on
//! [`crate::RequestCtx`], so the response construction (headers,
//! Server-Timing, nonce injection, ODF payload, cache tier) stays one code
//! path.

use crate::{DispatchDeps, RequestCtx, build_params_json};
use oxide_fw_dispatch::flow::Flow;

pub(crate) async fn stage_pipeline(d: &DispatchDeps, cx: &mut RequestCtx) -> Flow {
    let Some(renderer) = cx.page_renderer.clone() else {
        return Flow::Continue;
    };
    if !cx.req.method.eq_ignore_ascii_case("GET")
        || !d.experiments.is_empty()
        || cx.action_name.is_some()
        || cx.is_data_request
        || cx.endpoint_module_path.is_some()
        || cx.l0_eligible
        || cx.req_recording.is_some()
        || !cx.has_server_module
        || cx.module_path.is_none()
        || cx.route_id.is_none()
        || cx.route_id_for_render.is_none()
        || cx.loader_runner.is_none()
    {
        return Flow::Continue;
    }
    if !cx.middleware_module_paths.is_empty() && d.middleware_dispatcher.is_none() {
        return Flow::Continue;
    }

    let label = cx.label.clone();
    let started = cx.started;
    let metrics = std::sync::Arc::clone(&d.metrics);
    let session_codec = d.session_codec.clone();
    let session_before = cx.locals.session.clone();
    let params = cx.params.as_ref().expect("the stage order sets params");

    let route_for_render = cx
        .route_id_for_render
        .clone()
        .expect("gated on route_id_for_render");
    let mut render = oxide_fw_server::PageRenderInput::new(route_for_render, cx.req.url.clone());
    render.params = params.clone();
    render.layouts = cx.layout_ids.clone();
    render.error_route_id = cx.error_route_id.clone();
    render.locale = Some(cx.locals.locale.clone());
    render.nonce = Some(cx.request_nonce.clone());

    let trace = cx.req.trace.as_ref().and_then(|t| {
        t.to_traceparent(&t.parent_id)
            .map(|tp| serde_json::json!({"traceparent": tp, "tracestate": t.tracestate}))
    });
    let mut nodes = Vec::new();
    for spec in &cx.layout_module_paths {
        let mut linput = oxide_fw_server::LoaderRunInput::new(
            spec.path.to_string_lossy().to_string(),
            spec.id.clone(),
            cx.req.url.clone(),
        );
        linput.method.clone_from(&cx.req.method);
        linput.headers.clone_from(cx.req.headers.as_ref());
        linput.params = params.clone();
        linput.locale.clone_from(&cx.locals.locale);
        linput.trace.clone_from(&trace);
        nodes.push(oxide_fw_server::PipelineLoadNode {
            input: linput,
            needs_parent: spec.needs_parent,
        });
    }
    let page_index = nodes.len();
    let mp = cx.module_path.as_ref().expect("gated on module_path");
    let rid = cx.route_id.as_ref().expect("gated on route_id");
    let route_for_loader_page = rid.strip_suffix("/page").unwrap_or(rid).to_string();
    let mut pinput = oxide_fw_server::LoaderRunInput::new(
        mp.to_string_lossy().to_string(),
        route_for_loader_page,
        cx.req.url.clone(),
    );
    pinput.method.clone_from(&cx.req.method);
    pinput.headers.clone_from(cx.req.headers.as_ref());
    pinput.params = params.clone();
    pinput.locale.clone_from(&cx.locals.locale);
    pinput.trace = trace;
    nodes.push(oxide_fw_server::PipelineLoadNode {
        input: pinput,
        needs_parent: cx.needs_parent,
    });

    let middleware = oxide_fw_server::PipelineMiddlewareInput {
        modules: cx
            .middleware_module_paths
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect(),
        method: cx.req.method.clone(),
        url: cx.req.url.clone(),
        params: build_params_json(params),
        headers: cx.req.headers.as_ref().clone(),
        body: cx.endpoint_body.to_vec(),
        locals: cx.middleware_locals.clone(),
        resume_after: cx.req.mw_resume_after.clone(),
    };

    let fused_started = std::time::Instant::now();
    let outcome = match renderer
        .render_pipeline(oxide_fw_server::PagePipelineInput {
            render,
            middleware,
            loader_nodes: nodes,
            loader_page_index: Some(page_index),
        })
        .await
    {
        Ok(Some(o)) => o,
        Ok(None) => return Flow::Continue,
        Err(e) => {
            tracing::error!(
                code = %e.0.code,
                error = %e.0.message,
                route = %label,
                "framework pipeline failed",
            );
            metrics.observe(&label, started.elapsed(), 500);
            return Flow::Respond(oxide_fw_server::OxideResponse::html(
                500,
                format!(
                    "render error: {}",
                    oxide_fw_render::escape_text(&e.0.message)
                ),
            ));
        }
    };

    if let Some(err) = outcome.middleware.error {
        metrics.observe(&label, started.elapsed(), err.status);
        return Flow::Respond(oxide_fw_server::OxideResponse::json(
            err.status,
            serde_json::json!({"error": {
                "code": err.code,
                "message": err.message,
                "route": label,
            }}),
        ));
    }
    if let Some(out) = outcome.middleware.respond {
        metrics.observe(&label, started.elapsed(), out.status);
        let resp = crate::stages::middleware_respond(
            out,
            session_codec.as_deref(),
            session_before.as_ref(),
        );
        return Flow::Respond(resp);
    }
    if let Some((to, resume_after)) = outcome.middleware.rewrite {
        if let Some(re_dispatch) = d.self_dispatch.get() {
            let mut new_req = cx.req.clone();
            new_req.url = to;
            new_req.rewrite_hops = u8::try_from(cx.rewrite_hop + 1).unwrap_or(u8::MAX);
            new_req.mw_resume_after = Some(resume_after);
            return Flow::Respond(re_dispatch(new_req).await);
        }
        tracing::warn!(
            route = %&*label,
            rewrite = %to,
            "middleware rewrite: self-dispatch unavailable; serving with the chain's \
             accumulated state",
        );
    }

    crate::stages::finish_middleware_stage_with_ms(
        cx,
        outcome.middleware.locals,
        outcome.middleware.headers,
        outcome.middleware_ms,
        session_codec.as_deref(),
        session_before.as_ref(),
    );

    cx.prefetched_load = Some(match outcome.load_result {
        oxide_fw_server::PipelineLoadResult::Data(outputs) => {
            oxide_fw_dispatch::loads::LoadResult::Data(outputs)
        }
        oxide_fw_server::PipelineLoadResult::ShortCircuit(out) => {
            oxide_fw_dispatch::loads::LoadResult::ShortCircuit(std::sync::Arc::new(*out))
        }
        oxide_fw_server::PipelineLoadResult::Failed {
            index,
            code,
            message,
        } => oxide_fw_dispatch::loads::LoadResult::Failed {
            index,
            code,
            message,
        },
    });
    cx.prefetched_settles = outcome.settles;
    cx.prefetched_render = outcome.render;
    cx.prefetched_load_ms = Some(outcome.load_ms);
    let fused_total_ms = fused_started.elapsed().as_secs_f64() * 1000.0;
    cx.prefetched_render_ms =
        Some((fused_total_ms - outcome.middleware_ms - outcome.load_ms).max(0.0));
    cx.pipeline_done = true;
    Flow::Continue
}
