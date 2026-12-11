//! JSX-based OG image rendering for static prerender and runtime endpoint.
//!
//! This module integrates the JSX bundling and evaluation with the OG emission
//! pipeline, providing a `process_route_jsx` function that can be called from
//! `emit_og_images` when `og.use_jsx` is enabled.

use crate::emit::og::{CacheSource, OgEmissionResult};
use crate::{bundle_og_jsx_component, compute_og_jsx_cache_key, evaluate_og_jsx_component};
use oxide_fw_assets::{TakumiOgBackend, init_font_registry};
use oxide_fw_config::OxideConfig;
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Result of processing a single route with JSX-based OG rendering.
#[derive(Debug)]
#[allow(dead_code)]
struct JsxRouteResult {
    route_id: String,
    rels: Vec<String>,
    result: anyhow::Result<CacheSource>,
    slug: String,
    ext: String,
}

/// Emit static OG images using JSX components for all prerendered routes.
///
/// This is the JSX-enabled variant of `emit_og_images` that uses custom
/// React components instead of HTML templates.
#[allow(dead_code)]
pub async fn emit_og_images_jsx(
    rootp: &Path,
    dist: &Path,
    cfg: &OxideConfig,
    prerendered: &BTreeMap<String, Vec<String>>,
    site_url: &str,
    w: &mut dyn std::io::Write,
) -> anyhow::Result<OgEmissionResult> {
    let start = Instant::now();

    if !cfg.og.enabled || !cfg.og.static_prerender || prerendered.is_empty() {
        return Ok(OgEmissionResult::default());
    }

    if cfg.og.jsx_component.is_none() {
        anyhow::bail!("jsx_component must be set when use_jsx is enabled");
    }

    // Initialize font registry with merged font paths
    let font_paths = merge_font_paths(cfg);
    let fonts = init_font_registry(rootp, &font_paths);

    // Create backend
    let format = match cfg.og.format.as_str() {
        "webp" => takumi::prelude::OutputFormat::WebPLossless,
        _ => takumi::prelude::OutputFormat::Png,
    };
    let backend = TakumiOgBackend::new(fonts.clone(), cfg.og.width, cfg.og.height, format);

    // Prepare cache directory
    let cache_dir = rootp.join(".oxide").join("cache").join("og");
    fs::create_dir_all(&cache_dir)?;

    // Prepare output directory
    let out_dir = dist.join("_oxide").join("og");
    fs::create_dir_all(&out_dir)?;

    // Collect font file paths for cache key
    let font_files: Vec<PathBuf> = font_paths
        .iter()
        .map(|p| rootp.join(p))
        .filter(|p| p.is_file())
        .collect();

    // Bundle the JSX component once
    let jsx_component_path = cfg.og.jsx_component.as_ref().unwrap();
    let bundle = bundle_og_jsx_component(rootp, cfg, jsx_component_path, w).await?;

    // Process each prerendered route in parallel
    let results: Vec<_> = prerendered
        .par_iter()
        .map(|(route_id, rels)| {
            process_route_jsx(
                rootp,
                route_id,
                rels,
                dist,
                &cache_dir,
                &out_dir,
                &backend,
                cfg,
                site_url,
                &bundle,
                &font_files,
            )
        })
        .collect();

    // Wait for all async tasks to complete
    let mut futures = Vec::new();
    for result in results {
        futures.push(result);
    }
    let results = futures::future::join_all(futures).await;

    // Count results and rewrite HTML
    let mut total = 0;
    let mut cached = 0;
    let mut rendered = 0;

    for item in results {
        let (route_id, rels, result, slug, ext) = item;
        match result {
            Ok(source) => {
                total += 1;
                if source == CacheSource::Hit {
                    cached += 1;
                } else {
                    rendered += 1;
                }
                // Rewrite HTML meta tags for all rels of this route
                for rel in rels {
                    rewrite_html_og_tags(
                        dist,
                        &rel,
                        site_url,
                        &slug,
                        &ext,
                        cfg.og.width,
                        cfg.og.height,
                    )?;
                }
            }
            Err(e) => {
                tracing::warn!(
                    code = "AST-OG-EMIT",
                    route = %route_id,
                    error = %e,
                    "failed to generate OG image (JSX)"
                );
                let _ = writeln!(
                    w,
                    "warn: [AST-OG-EMIT] route `{route_id}` OG generation failed: {e}"
                );
            }
        }
    }

    let elapsed_ms = start.elapsed().as_millis();

    outln!(
        w,
        "og:js {total} card(s) -> dist/_oxide/og/ ({cached} cached, {rendered} rendered in {elapsed_ms}ms)"
    );

    Ok(OgEmissionResult {
        total,
        cached,
        rendered,
        elapsed_ms,
    })
}

/// Process a single route's OG image using the JSX component.
#[allow(dead_code)]
async fn process_route_jsx(
    rootp: &Path,
    route_id: &str,
    rels: &[String],
    dist: &Path,
    cache_dir: &Path,
    out_dir: &Path,
    backend: &TakumiOgBackend,
    cfg: &OxideConfig,
    site_url: &str,
    bundle: &crate::build::bundle_og_jsx::OgJsxBundle,
    font_files: &[PathBuf],
) -> (
    String,
    Vec<String>,
    anyhow::Result<CacheSource>,
    String,
    String,
) {
    // Extract metadata from the first prerendered HTML file
    let (title, description, locale, url_path) = if let Some(first_rel) = rels.first() {
        let html_path = dist.join(first_rel);
        crate::emit::og::extract_og_metadata(&html_path, route_id, site_url).unwrap_or_else(|_| {
            (
                route_id.to_string(),
                String::new(),
                "en".to_string(),
                route_id.to_string(),
            )
        })
    } else {
        (
            route_id.to_string(),
            String::new(),
            "en".to_string(),
            route_id.to_string(),
        )
    };

    // Determine output slug and extension
    let slug = crate::emit::og::route_id_to_slug(route_id);
    let ext = match cfg.og.format.as_str() {
        "webp" => "webp",
        _ => "png",
    };

    // Compute cache key including JSX source hash
    let cache_key = compute_og_jsx_cache_key(
        bundle,
        &title,
        &description,
        &locale,
        &url_path,
        cfg.og.brand_name.as_deref(),
        &cfg.og.accent_color,
        &cfg.og.background,
        &cfg.og.foreground,
        cfg.og.width,
        cfg.og.height,
        &cfg.og.format,
        font_files,
    );

    let cache_file = cache_dir.join(format!("{cache_key}.{ext}"));
    let out_file = out_dir.join(format!("{slug}.{ext}"));

    // Check cache
    let source = if cache_file.is_file() {
        // Cache hit: copy to output
        if let Err(e) = fs::copy(&cache_file, &out_file) {
            Err(e.into())
        } else {
            Ok(CacheSource::Hit)
        }
    } else {
        // Cache miss: render via JSX component
        let props = serde_json::json!({
            "title": title,
            "description": description,
            "brand": cfg.og.brand_name.as_deref().unwrap_or(""),
            "locale": locale,
            "path": url_path,
            "width": cfg.og.width,
            "height": cfg.og.height,
            "config": {
                "accentColor": cfg.og.accent_color,
                "background": cfg.og.background,
                "foreground": cfg.og.foreground,
                "brandName": cfg.og.brand_name,
                "width": cfg.og.width,
                "height": cfg.og.height,
                "format": cfg.og.format,
            }
        });

        let html = match evaluate_og_jsx_component(rootp, bundle, props).await {
            Ok(html) => html,
            Err(e) => {
                return (
                    route_id.to_string(),
                    rels.to_vec(),
                    Err(e),
                    slug,
                    ext.to_string(),
                );
            }
        };

        match backend.render_html(&html) {
            Ok(bytes) => {
                if let Err(e) = fs::write(&cache_file, &bytes) {
                    Err(e.into())
                } else if let Err(e) = out_file
                    .parent()
                    .map(fs::create_dir_all)
                    .transpose()
                    .and_then(|_| fs::write(&out_file, &bytes))
                {
                    Err(e.into())
                } else {
                    Ok(CacheSource::Miss)
                }
            }
            Err(e) => Err(e.into()),
        }
    };

    (
        route_id.to_string(),
        rels.to_vec(),
        source,
        slug,
        ext.to_string(),
    )
}

/// Merge font paths from `og.font_paths`, `og.jsx_font_paths`, and auto-discovery.
#[allow(dead_code)]
fn merge_font_paths(cfg: &OxideConfig) -> Vec<String> {
    let mut paths = Vec::new();

    // Explicit font paths from config
    paths.extend(cfg.og.font_paths.clone());

    // JSX-specific font paths
    paths.extend(cfg.og.jsx_font_paths.clone());

    // Auto-discovery paths (added by init_font_registry if empty)
    // We don't add them here since init_font_registry handles auto-discovery

    paths
}

/// Rewrite the HTML file's OG meta tags to point to the generated image.
#[allow(dead_code)]
fn rewrite_html_og_tags(
    dist: &Path,
    rel: &str,
    site_url: &str,
    slug: &str,
    ext: &str,
    width: u32,
    height: u32,
) -> anyhow::Result<()> {
    crate::emit::og::rewrite_html_og_tags(dist, rel, site_url, slug, ext, width, height)
}

/// Synchronous wrapper for `emit_og_images_jsx` for use in synchronous contexts.
/// Uses a simple tokio runtime to block on the async function.
pub fn emit_og_images_jsx_sync(
    rootp: &Path,
    dist: &Path,
    cfg: &OxideConfig,
    prerendered: &BTreeMap<String, Vec<String>>,
    site_url: &str,
    w: &mut dyn std::io::Write,
) -> anyhow::Result<OgEmissionResult> {
    let mut buf = Vec::new();
    let res = std::thread::scope(|s| {
        s.spawn(|| -> anyhow::Result<OgEmissionResult> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(emit_og_images_jsx(
                rootp,
                dist,
                cfg,
                prerendered,
                site_url,
                &mut buf,
            ))
        })
        .join()
        .map_err(|_| anyhow::anyhow!("OG JSX worker thread panicked"))?
    });
    let _ = w.write_all(&buf);
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxide_fw_config::OxideConfig;

    #[test]
    fn test_merge_font_paths() {
        let mut cfg = OxideConfig::default();
        cfg.og.font_paths = vec!["fonts/a.ttf".to_string()];
        cfg.og.jsx_font_paths = vec!["fonts/b.ttf".to_string()];

        let merged = merge_font_paths(&cfg);
        assert_eq!(merged.len(), 2);
        assert!(merged.contains(&"fonts/a.ttf".to_string()));
        assert!(merged.contains(&"fonts/b.ttf".to_string()));
    }
}
