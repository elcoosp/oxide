//! The rsvelte-backed native Svelte compiler (C04 re-opened) —
//! `rsvelte_svelte_compile` behind the `native-svelte-rsvelte` feature,
//! mutually exclusive with the `svelte-compiler` backend (`native-svelte`).
//!
//! # Output contract
//!
//! The oracle is the `tooling:svelte-compile` handler in
//! `crates/jshost/worker/oxide-worker.mjs`: `svelte.compile(source, {
//! filename, generate: 'dom'|'ssr', css: 'injected' })`, then the emitted
//! `js.code`. rsvelte's simple entry has no `css`/`dev`/`hmr` option:
//! - `Generate::Dom | Ssr` maps onto `Target::Client | Server`.
//! - CSS injection is per-component upstream (`<svelte:options
//!   css="injected" />`); when rsvelte returns a separate stylesheet the
//!   adapter recompiles with that option synthesized, so the emitted JS
//!   carries the style exactly like the worker's forced `css:'injected'`.
//! - `dev` is accepted and ignored (the seam passes `dev: false` today;
//!   there is no dev-mode output to reproduce yet).
//!
//! rsvelte reproduces svelte **5.59.1** output (it emits the
//! `svelte/internal/init-operations` import that landed in 5.59), so a
//! project using this backend must resolve svelte ≥5.59 — against 5.57
//! the bundle fails to resolve that import (measured 2026-12-11).
//!
//! rsvelte is runes-only. A legacy component (`export let`, `on:` event
//! directives, `<svelte:options runes={false}>`) it rejects is classified
//! [`LEGACY_SVELTE_ERROR_CODE`] (`CMP-SVT-002`) so the precompile pass can
//! fall back to the Node pool per file under `Backend::Auto`; under
//! `Backend::Native` the same error stays a hard failure.

use crate::native::{
    CompileOutput, CompileRequest, Generate, LEGACY_SVELTE_ERROR_CODE, NativeCompiler,
};
use crate::{OxideError, Result};
use rsvelte_svelte_compile::{CompileOptions, Target};

/// The pinned rsvelte revision — the D40 CAS key dimension (an upstream
/// rev bump invalidates rsvelte-compiled artifacts for free).
pub const UPSTREAM_REV: &str = "73e43d6692691bcac63455ced4325ba69b1b5909";

const BACKEND_FIX: &str =
    "set framework.compilerBackend to 'auto' or 'node' to use the Node tooling pool";

/// The rsvelte-backed Svelte backend (`svelte-rsvelte`, git-pinned rev).
pub struct SvelteRsvelteNative;

impl SvelteRsvelteNative {
    /// The pinned upstream revision — the D40 CAS key dimension.
    #[must_use]
    pub fn upstream_version() -> &'static str {
        UPSTREAM_REV
    }

    /// The official Svelte version rsvelte reproduces (`5.59.1` at the pin).
    #[must_use]
    pub fn svelte_version() -> &'static str {
        rsvelte_svelte_compile::VERSION
    }
}

fn options_for(req: &CompileRequest<'_>) -> CompileOptions {
    CompileOptions {
        filename: req.path.display().to_string(),
        generate: if req.generate == Generate::Ssr {
            Target::Server
        } else {
            Target::Client
        },
        ..Default::default()
    }
}

/// Whether an rsvelte rejection is the runes-only legacy wall (classified
/// `CMP-SVT-002`, pool-fallback-eligible under `auto`) rather than a
/// genuine compile failure. Consulted only on error, so a source-marker
/// false positive merely reroutes the file to the Node pool, which then
/// reports its own verdict.
fn is_legacy_unsupported(source: &str, code: &str, message: &str) -> bool {
    let diag = format!("{code} {message}").to_lowercase();
    if diag.contains("legacy")
        || diag.contains("runes mode")
        || diag.contains("requires runes")
        || diag.contains("export let")
    {
        return true;
    }
    source.contains("export let")
        || source.contains("export var")
        || source.contains("runes={false}")
        || source.contains("runes={ false }")
        // `on:` event directives (`on:click`, `on:input`, ...) — runes mode
        // uses `onclick` props. The leading space/bracket variants cover
        // the attribute position in markup.
        || source.contains(" on:")
        || source.contains("\non:")
        || source.contains("<on:")
}

fn error_for(req: &CompileRequest<'_>, code: &str, message: &str, legacy: bool) -> OxideError {
    let (err_code, msg) = if legacy {
        (
            LEGACY_SVELTE_ERROR_CODE,
            format!(
                "native svelte compile failed for {}: legacy Svelte syntax is not supported by the rsvelte backend: {message} ({code})",
                req.path.display()
            ),
        )
    } else {
        (
            "CMP-SVT-001",
            format!(
                "native svelte compile failed for {}: {message} ({code})",
                req.path.display()
            ),
        )
    };
    let mut d = oxide_fw_diagnostics::Diagnostic::error(err_code, msg);
    d.fix = Some(BACKEND_FIX.into());
    OxideError(Box::new(d))
}

/// The source with `css="injected"` synthesized on its `<svelte:options>`
/// tag (created at the top when absent, an existing `css` attribute value
/// rewritten when present) — rsvelte's own per-component injection switch,
/// used to reproduce the worker's forced `css: 'injected'`.
fn injected_source(source: &str) -> String {
    if let Some(tag_start) = source.find("<svelte:options") {
        let Some(rel_end) = source[tag_start..].find('>') else {
            return source.to_string();
        };
        let tag_end = tag_start + rel_end;
        let tag = &source[tag_start..tag_end];
        if let Some(css_at) = tag.find("css=") {
            // Rewrite the existing css attribute's value in place.
            let value_at = tag_start + css_at + "css=".len();
            let rest = &source[value_at..];
            let quote = rest.chars().next().unwrap_or('"');
            if (quote == '"' || quote == '\'')
                && let Some(close) = rest[1..].find(quote)
            {
                let mut out = String::with_capacity(source.len());
                out.push_str(&source[..=value_at]);
                out.push_str("injected");
                out.push_str(&source[value_at + 1 + close..]);
                return out;
            }
            return source.to_string();
        }
        // Insert before the tag close — and before the `/` when the tag
        // is self-closing (`<svelte:options ... />`).
        let bytes = source.as_bytes();
        let mut close_at = tag_end;
        while close_at > tag_start && bytes[close_at - 1].is_ascii_whitespace() {
            close_at -= 1;
        }
        let insert_at = if close_at > tag_start && bytes[close_at - 1] == b'/' {
            close_at - 1
        } else {
            tag_end
        };
        let mut out = String::with_capacity(source.len() + 16);
        out.push_str(&source[..insert_at]);
        out.push_str(" css=\"injected\" ");
        out.push_str(&source[insert_at..]);
        out
    } else {
        format!("<svelte:options css=\"injected\" />\n{source}")
    }
}

impl NativeCompiler for SvelteRsvelteNative {
    fn framework(&self) -> &'static str {
        "svelte"
    }

    fn id(&self) -> &'static str {
        "svelte-rsvelte"
    }

    fn version(&self) -> String {
        Self::upstream_version().to_string()
    }

    fn handles(&self, ext: &str) -> bool {
        ext == "svelte"
    }

    fn compile(&self, req: &CompileRequest<'_>) -> Result<CompileOutput> {
        let options = options_for(req);
        let result = rsvelte_svelte_compile::compile(req.source, &options).map_err(|e| {
            let legacy = is_legacy_unsupported(req.source, &e.code, &e.message);
            error_for(req, &e.code, &e.message, legacy)
        })?;
        // `css: 'injected'` parity: rsvelte returns a separate stylesheet
        // unless the component opts into injection itself. Recompile with
        // the option synthesized so the style rides the emitted JS (the
        // precompile seam carries `js` only). The recompile's js is the
        // upstream lowering of the same component — not a hand-rolled
        // style append. If it somehow fails, fall back to the plain
        // result with the stylesheet on the `css` field.
        let (js, css, source_map) = match result.css.as_deref() {
            Some(css) if !css.is_empty() => {
                let injected = injected_source(req.source);
                match rsvelte_svelte_compile::compile(&injected, &options) {
                    Ok(second) => (second.js.code, None, Some(second.js.map)),
                    Err(_) => (
                        result.js.code.clone(),
                        Some(css.to_string()),
                        Some(result.js.map.clone()),
                    ),
                }
            }
            _ => (result.js.code, None, Some(result.js.map)),
        };
        Ok(CompileOutput {
            js,
            css,
            warnings: result
                .warnings
                .iter()
                .map(|w| format!("{}: {}", w.code, w.message))
                .collect(),
            source_map: source_map.filter(|m| !m.is_empty()),
        })
    }

    fn health_fixture(&self) -> (&'static str, &'static str) {
        (
            "health-fixture.svelte",
            "<script>let n = $state(1);</script><p>{n}</p>",
        )
    }
}
