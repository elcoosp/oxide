//! C04 re-opened spike — the rsvelte-backed native Svelte compiler
//! (`rsvelte_svelte_compile`, git-pinned) behind the
//! `native-svelte-rsvelte` feature, exercised through the
//! `SvelteRsvelteNative` seam adapter (the shape the precompile pass
//! consumes), mirroring `svelte_native_spike.rs` for the incumbent.
//!
//! # What this spike must prove
//!
//! 1. Svelte 5 runes (`$state`, `$derived`, `$props`) compile for both
//!    targets (`Dom`/`Ssr` → rsvelte `Client`/`Server`).
//! 2. A TypeScript `<script lang="ts">` compiles (rsvelte lowers types).
//! 3. Worker parity on CSS: the pool forces `css: 'injected'`; rsvelte
//!    injects only per-component, so the adapter's synthesized
//!    `<svelte:options css="injected" />` recompile must land the style
//!    text inside the emitted JS with no separate css artifact.
//! 4. Warning text passes through.
//! 5. Legacy syntax (`export let`, `on:click`) is classified
//!    `CMP-SVT-002` — the shape the `auto` → Node-pool fallback keys on.
//! 6. The health fixture compiles (the registry probe depends on it).
//!
//! Run: `cargo test -p oxide-fw-compiler --features native-svelte-rsvelte
//! --test svelte_rsvelte_spike`
#![cfg(feature = "native-svelte-rsvelte")]

use oxide_fw_compiler::native::{
    CompileRequest, Generate, LEGACY_SVELTE_ERROR_CODE, NativeCompiler,
};
use oxide_fw_compiler::svelte_rsvelte::SvelteRsvelteNative;
use std::path::Path;

fn compile(
    source: &str,
    generate: Generate,
) -> oxide_fw_compiler::Result<oxide_fw_compiler::native::CompileOutput> {
    SvelteRsvelteNative.compile(&CompileRequest {
        path: Path::new("src/components/Counter.svelte"),
        source,
        generate,
        dev: false,
    })
}

const RUNES: &str = r"<script>
let { start } = $props();
let count = $state(start);
let doubled = $derived(count * 2);
</script>

<button onclick={() => count += 1}>{count} / {doubled}</button>
";

const WITH_STYLE: &str = r#"<p class="who">hello</p>

<style>
.who { color: green; }
</style>
"#;

#[test]
fn spike_runes_compile_for_client_and_server() {
    for generate in [Generate::Dom, Generate::Ssr] {
        let out = compile(RUNES, generate).expect("runes fixture compiles");
        assert_ne!(out.js, "", "non-empty js for {generate:?}");
        assert!(
            !out.js.contains("$state(") && !out.js.contains("$derived("),
            "runes are compiled away, not passed through verbatim"
        );
    }
}

#[test]
fn spike_ts_script_compiles() {
    let out = compile(
        "<script lang=\"ts\">let n: number = $state(1);</script><p>{n}</p>",
        Generate::Dom,
    )
    .expect("TS script fixture compiles");
    assert_ne!(out.js, "");
}

#[test]
fn spike_css_injected_matches_the_worker_option() {
    let out = compile(WITH_STYLE, Generate::Dom).expect("styled fixture compiles");
    assert!(
        out.js.contains("green"),
        "css:'injected' parity: the style text rides the emitted JS, got: {}",
        &out.js[..out.js.len().min(400)]
    );
    assert_eq!(
        out.css, None,
        "no separate css artifact on the injected path"
    );
}

#[test]
fn spike_css_injected_with_existing_svelte_options() {
    let out = compile(
        "<svelte:options runes={true} /><p class=\"who\">hello</p><style>.who { color: green; }</style>",
        Generate::Dom,
    )
    .expect("styled fixture with existing options compiles");
    assert!(out.js.contains("green"), "style rides the emitted JS");
    assert_eq!(out.css, None);
}

#[test]
fn spike_warning_text_passes_through() {
    let out = compile(
        "<p>no matching</p>\n<style>.unused { color: red; }</style>",
        Generate::Dom,
    )
    .expect("warn fixture compiles");
    assert!(
        !out.warnings.is_empty(),
        "the unused-selector warning passes through"
    );
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("css_unused_selector") || w.contains("Unused")),
        "warning carries its upstream code/text, got: {:?}",
        out.warnings
    );
}

#[test]
fn spike_legacy_syntax_is_classified_cmp_svt_002() {
    // `export let` is the hard legacy wall (upstream `legacy_export_invalid`).
    // `on:click` is NOT: rsvelte compiles it in runes mode with an
    // `event_directive_deprecated` warning (probed 2026-12-10).
    let legacy = "<script>export let count;</script><p>{count}</p>";
    let err = compile(legacy, Generate::Dom)
        .expect_err("legacy syntax is rejected by the runes-only backend");
    assert_eq!(
        err.0.code, LEGACY_SVELTE_ERROR_CODE,
        "legacy rejection is the classified fallback code, got {}: {}",
        err.0.code, err.0.message
    );
    let fix = err.0.fix.clone().unwrap_or_default();
    assert!(
        fix.contains("compilerBackend"),
        "the fix names the escape hatch, got: {fix}"
    );
}

#[test]
fn spike_health_fixture_compiles() {
    let (name, src) = SvelteRsvelteNative.health_fixture();
    let out = SvelteRsvelteNative
        .compile(&CompileRequest {
            path: Path::new(name),
            source: src,
            generate: Generate::Dom,
            dev: false,
        })
        .expect("health fixture compiles");
    assert_ne!(out.js, "");
}

#[test]
fn spike_identity_and_cas_shape() {
    let backend = SvelteRsvelteNative;
    assert_eq!(backend.framework(), "svelte");
    assert_eq!(backend.id(), "svelte-rsvelte");
    assert!(backend.handles("svelte"));
    assert!(!backend.handles("vue"));
    let cas = oxide_fw_compiler::native::cas_tool_version(&backend);
    assert_eq!(cas, format!("native:svelte-rsvelte@{}", backend.version()));
    assert_ne!(SvelteRsvelteNative::svelte_version(), "");
}
