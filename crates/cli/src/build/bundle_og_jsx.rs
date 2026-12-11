//! JSX bundling for custom OG images.
//!
//! Uses Rolldown to bundle a single TSX/JSX file into a standalone ESM module
//! that can be evaluated in a Node.js worker to render the component to HTML.

use crate::*;
use oxide_fw_bundler::{BundleEnv, BundleOptions, Bundler, ChunkKind, RolldownBundler};
use oxide_fw_config::OxideConfig;
use std::path::{Path, PathBuf};
use tokio::process::Command as TokioCommand;

/// Result of bundling an OG JSX component.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct OgJsxBundle {
    /// The bundled JavaScript code as a string.
    pub code: String,
    /// The absolute path to the entry file (for cache keying).
    pub entry_path: PathBuf,
    /// Hash of the source file content (for cache invalidation).
    pub source_hash: String,
}

/// Bundle a single TSX/JSX file for OG image rendering.
///
/// This creates a minimal Rolldown bundle with:
/// - Single entry point (the JSX component file)
/// - ESM output format
/// - Node.js platform (for SSR evaluation)
/// - React JSX runtime
/// - No code splitting (single file output)
/// - Externalized `react`, `react-dom`, and `react/jsx-runtime` (provided by worker)
#[allow(dead_code)]
pub async fn bundle_og_jsx_component(
    rootp: &Path,
    _cfg: &OxideConfig,
    jsx_component_path: &str,
    w: &mut dyn std::io::Write,
) -> anyhow::Result<OgJsxBundle> {
    let entry_path = rootp.join(jsx_component_path);

    // Read the source file for hashing
    let source_code = std::fs::read_to_string(&entry_path).map_err(|e| {
        anyhow::anyhow!(
            "Failed to read JSX component {}: {}",
            entry_path.display(),
            e
        )
    })?;

    let source_hash = blake3::hash(source_code.as_bytes()).to_hex().to_string();

    outln!(
        w,
        "og:js bundling {} (hash: {})",
        jsx_component_path,
        &source_hash[..16]
    );

    // Prepare bundle options for a single-file ESM bundle targeting Node.js
    let out_dir = rootp.join(".oxide").join("cache").join("og-jsx");
    std::fs::create_dir_all(&out_dir)?;

    let mut entries = std::collections::BTreeMap::new();
    entries.insert("og-card".to_string(), entry_path.clone());

    let opts = BundleOptions {
        env: BundleEnv::Ssr, // Node.js platform for SSR
        entries,
        out_dir: out_dir.clone(),
        minify: false, // Keep readable for debugging
        sourcemap: true,
        externals: vec![
            "react".to_string(),
            "react-dom".to_string(),
            "react-dom/server".to_string(),
            "react/jsx-runtime".to_string(),
            "react/jsx-dev-runtime".to_string(),
        ],
        define: std::collections::BTreeMap::new(),
        tsconfig_paths: std::collections::BTreeMap::new(),
        build_secret: String::new(),
        precompiled: std::collections::BTreeMap::new(),
        jsx_import_source: Some("react".to_string()),
        transform_hook: None,
        resolve_hook: None,
        load_hook: None,
        render_chunk_hook: None,
        generate_bundle_hook: None,
        transform_html_hook: None,
        vendor_groups: Vec::new(),
        css_transform: None,
        inline_dynamic_imports: true, // Single file output
        resolve_conditions: Some(vec![
            "worker".to_string(),
            "browser".to_string(),
            "import".to_string(),
            "module".to_string(),
            "default".to_string(),
        ]),
        virtual_modules: std::collections::BTreeMap::new(),
    };

    let bundler = RolldownBundler::new(rootp);
    let output = bundler.bundle(&opts).map_err(|e| {
        persist_diagnostics(rootp, std::slice::from_ref(&e.0));
        anyhow::anyhow!("{}: {}", e.0.code, e.0.message)
    })?;

    // Find the entry chunk (should be the only one with inline_dynamic_imports)
    let entry_chunk = output
        .chunks
        .iter()
        .find(|c| matches!(c.kind, ChunkKind::Entry))
        .ok_or_else(|| anyhow::anyhow!("No entry chunk found in OG JSX bundle output"))?;

    let chunk_path = if Path::new(&entry_chunk.file).is_absolute() {
        PathBuf::from(&entry_chunk.file)
    } else {
        out_dir.join(&entry_chunk.file)
    };
    let code = std::fs::read_to_string(&chunk_path).map_err(|e| {
        anyhow::anyhow!(
            "Failed to read bundled chunk {}: {}",
            chunk_path.display(),
            e
        )
    })?;

    // Print diagnostics if any
    for diag in &output.diagnostics {
        if diag.severity == oxide_fw_diagnostics::Severity::Error {
            outln!(w, "error: [{}] {}", diag.code, diag.message);
        } else {
            outln!(w, "warn: [{}] {}", diag.code, diag.message);
        }
    }

    // If there are errors, fail
    if output
        .diagnostics
        .iter()
        .any(|d| d.severity == oxide_fw_diagnostics::Severity::Error)
    {
        anyhow::bail!("OG JSX bundling failed with errors");
    }

    outln!(
        w,
        "og:js bundled {} -> {} bytes",
        jsx_component_path,
        code.len()
    );

    Ok(OgJsxBundle {
        code,
        entry_path,
        source_hash,
    })
}

/// Evaluate the bundled JSX component using Node.js to render it to HTML.
///
/// Writes the bundled code to a temporary file, creates a wrapper script that
/// imports the component and renders it with the given props using
/// `react-dom/server`, then executes it with Node.js.
#[allow(dead_code)]
pub async fn evaluate_og_jsx_component(
    rootp: &Path,
    bundle: &OgJsxBundle,
    props: serde_json::Value,
) -> anyhow::Result<String> {
    let temp_dir = rootp.join(".oxide").join("cache").join("og-jsx-eval");
    std::fs::create_dir_all(&temp_dir)?;
    let id = uuid::Uuid::new_v4();
    let bundle_file = format!("og-bundle-{id}.mjs");
    let bundle_path = temp_dir.join(&bundle_file);
    std::fs::write(&bundle_path, &bundle.code)?;

    let wrapper_code = format!(
        r#"
// OG JSX component evaluator - auto-generated
import {{ renderToString }} from "react-dom/server";
import {{ createElement }} from "react";
import * as mod from "./{bundle_file}";

const Component = mod.default?.default ?? mod.default ?? null;
if (!Component) {{
    throw new Error("No default export found in OG JSX component");
}}

const props = {props};
const html = renderToString(createElement(Component, props));
console.log("__OXIDE_OG_HTML_START__");
console.log(html);
console.log("__OXIDE_OG_HTML_END__");
"#
    );

    let wrapper_path = temp_dir.join(format!("og-eval-{id}.mjs"));
    std::fs::write(&wrapper_path, wrapper_code)?;

    let output = TokioCommand::new("node")
        .args(["--no-warnings", wrapper_path.to_string_lossy().as_ref()])
        .current_dir(rootp)
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to execute Node.js: {}", e))?;

    let _ = std::fs::remove_file(&wrapper_path);
    let _ = std::fs::remove_file(&bundle_path);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Node.js execution failed: {}", stderr);
    }

    // Extract HTML from output
    let stdout = String::from_utf8_lossy(&output.stdout);
    let start_marker = "__OXIDE_OG_HTML_START__";
    let end_marker = "__OXIDE_OG_HTML_END__";

    if let Some(start) = stdout.find(start_marker) {
        let after_start = &stdout[start + start_marker.len()..];
        if let Some(end) = after_start.find(end_marker) {
            let html = after_start[..end].trim().to_string();
            return Ok(html);
        }
    }

    anyhow::bail!(
        "Failed to extract HTML from JSX evaluation output: {}",
        stdout
    );
}

/// Compute a cache key for the OG JSX bundle that includes the source hash.
#[allow(dead_code)]
pub fn compute_og_jsx_cache_key(
    bundle: &OgJsxBundle,
    title: &str,
    description: &str,
    locale: &str,
    url_path: &str,
    brand_name: Option<&str>,
    accent_color: &str,
    background: &str,
    foreground: &str,
    width: u32,
    height: u32,
    format: &str,
    font_files: &[PathBuf],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"jsx-v1\0"); // Version prefix for future compatibility
    hasher.update(bundle.source_hash.as_bytes());
    hasher.update(b"\0");
    hasher.update(title.as_bytes());
    hasher.update(b"\0");
    hasher.update(description.as_bytes());
    hasher.update(b"\0");
    hasher.update(locale.as_bytes());
    hasher.update(b"\0");
    hasher.update(url_path.as_bytes());
    hasher.update(b"\0");
    if let Some(b) = brand_name {
        hasher.update(b.as_bytes());
    }
    hasher.update(b"\0");
    hasher.update(accent_color.as_bytes());
    hasher.update(b"\0");
    hasher.update(background.as_bytes());
    hasher.update(b"\0");
    hasher.update(foreground.as_bytes());
    hasher.update(b"\0");
    hasher.update(width.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(height.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(format.as_bytes());
    hasher.update(b"\0");

    // Hash font file contents for cache invalidation
    for font_path in font_files {
        if let Ok(bytes) = std::fs::read(font_path) {
            hasher.update(&bytes);
        }
    }

    hasher.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_compute_og_jsx_cache_key_deterministic() {
        let bundle = OgJsxBundle {
            code: String::new(),
            entry_path: PathBuf::from("src/og/card.tsx"),
            source_hash: "abc123".to_string(),
        };
        let key1 = compute_og_jsx_cache_key(
            &bundle,
            "Test Title",
            "Test Description",
            "en",
            "/test",
            Some("Brand"),
            "#1D4ED8",
            "#F8FAFC",
            "#0F172A",
            1200,
            630,
            "png",
            &[],
        );
        let key2 = compute_og_jsx_cache_key(
            &bundle,
            "Test Title",
            "Test Description",
            "en",
            "/test",
            Some("Brand"),
            "#1D4ED8",
            "#F8FAFC",
            "#0F172A",
            1200,
            630,
            "png",
            &[],
        );
        assert_eq!(key1, key2);
        assert_eq!(key1.len(), 64); // BLAKE3 hex is 64 chars
    }

    #[test]
    fn test_compute_og_jsx_cache_key_changes_with_source() {
        let bundle1 = OgJsxBundle {
            code: String::new(),
            entry_path: PathBuf::from("src/og/card.tsx"),
            source_hash: "hash1".to_string(),
        };
        let bundle2 = OgJsxBundle {
            code: String::new(),
            entry_path: PathBuf::from("src/og/card.tsx"),
            source_hash: "hash2".to_string(),
        };
        let key1 = compute_og_jsx_cache_key(
            &bundle1,
            "Title",
            "Desc",
            "en",
            "/",
            None,
            "#1D4ED8",
            "#F8FAFC",
            "#0F172A",
            1200,
            630,
            "png",
            &[],
        );
        let key2 = compute_og_jsx_cache_key(
            &bundle2,
            "Title",
            "Desc",
            "en",
            "/",
            None,
            "#1D4ED8",
            "#F8FAFC",
            "#0F172A",
            1200,
            630,
            "png",
            &[],
        );
        assert_ne!(key1, key2);
    }
}
