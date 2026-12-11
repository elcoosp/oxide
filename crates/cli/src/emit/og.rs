//! Static OG image emission at build time with BLAKE3 incremental cache.
//!
//! When `og.enabled && og.static_prerender`, this module generates OG cards
//! for every prerendered route, caches them by content hash, and rewrites
//! the HTML meta tags to point to the generated images.

use oxide_fw_assets::{OgCacheKeyInput, TakumiOgBackend, compute_og_cache_key, init_font_registry};
use oxide_fw_config::OxideConfig;
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Result of OG emission.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct OgEmissionResult {
    pub total: usize,
    pub cached: usize,
    pub rendered: usize,
    pub elapsed_ms: u128,
}

/// Emit static OG images for all prerendered routes.
///
/// Called during `phase_emit` just before adapter emission so that
/// `dist/_oxide/og/` is included in the deploy artifact.
pub fn emit_og_images(
    rootp: &Path,
    dist: &Path,
    cfg: &OxideConfig,
    prerendered: &std::collections::BTreeMap<String, Vec<String>>,
    site_url: &str,
    w: &mut dyn std::io::Write,
) -> anyhow::Result<OgEmissionResult> {
    // If JSX component is configured, delegate to JSX-based emission
    if cfg.og.use_jsx && cfg.og.jsx_component.is_some() {
        return crate::emit::og_jsx::emit_og_images_jsx_sync(
            rootp,
            dist,
            cfg,
            prerendered,
            site_url,
            w,
        );
    }

    // ... existing HTML/template-based emission logic
    let start = Instant::now();

    if !cfg.og.enabled || !cfg.og.static_prerender || prerendered.is_empty() {
        return Ok(OgEmissionResult::default());
    }

    // Initialize font registry once per process
    let font_paths = merge_font_paths(cfg);
    let fonts = init_font_registry(rootp, &font_paths);

    // Create backend
    let format = match cfg.og.format.as_str() {
        "webp" => takumi::prelude::OutputFormat::WebPLossless,
        _ => takumi::prelude::OutputFormat::Png,
    };
    let backend = TakumiOgBackend::new(fonts, cfg.og.width, cfg.og.height, format);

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

    // Build HTML template if provided
    let template = cfg.og.template_html.as_deref();

    // Process each prerendered route in parallel
    let results: Vec<_> = prerendered
        .par_iter()
        .map(|(route_id, rels)| {
            process_route(
                route_id,
                rels,
                dist,
                &cache_dir,
                &out_dir,
                &backend,
                cfg,
                site_url,
                template,
                &font_files,
            )
        })
        .collect();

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
                    "failed to generate OG image"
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
        "og: {total} card(s) -> dist/_oxide/og/ ({cached} cached, {rendered} rendered in {elapsed_ms}ms)"
    );

    Ok(OgEmissionResult {
        total,
        cached,
        rendered,
        elapsed_ms,
    })
}

#[derive(PartialEq, Eq, Debug)]
pub enum CacheSource {
    Hit,
    Miss,
}

/// Process a single route's OG image.
pub fn process_route(
    route_id: &str,
    rels: &[String],
    dist: &Path,
    cache_dir: &Path,
    out_dir: &Path,
    backend: &TakumiOgBackend,
    cfg: &OxideConfig,
    site_url: &str,
    template: Option<&str>,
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
        extract_og_metadata(&html_path, route_id, site_url).unwrap_or_else(|_| {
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
    let slug = route_id_to_slug(route_id);
    let ext = match cfg.og.format.as_str() {
        "webp" => "webp",
        _ => "png",
    };

    // Compute cache key
    let cache_key = compute_og_cache_key(&OgCacheKeyInput {
        title: &title,
        description: &description,
        locale: &locale,
        url_path: &url_path,
        brand_name: cfg.og.brand_name.as_deref(),
        accent_color: &cfg.og.accent_color,
        background: &cfg.og.background,
        foreground: &cfg.og.foreground,
        template_html: template,
        width: cfg.og.width,
        height: cfg.og.height,
        format: &cfg.og.format,
        font_files,
    });

    let cache_file = cache_dir.join(format!("{cache_key}.{ext}"));
    let out_file = out_dir.join(format!("{slug}.{ext}"));
    if let Some(parent) = out_file.parent() {
        let _ = fs::create_dir_all(parent);
    }

    // Check cache
    let source = if cache_file.is_file() {
        // Cache hit: copy to output
        if let Err(e) = fs::copy(&cache_file, &out_file) {
            Err(e.into())
        } else {
            Ok(CacheSource::Hit)
        }
    } else {
        // Cache miss: render
        let html = if let Some(tmpl) = template {
            interpolate_template(tmpl, &title, &description, cfg, &locale, &url_path)
        } else {
            build_default_og_html(&title, &description, cfg, &locale, &url_path)
        };

        match backend.render_html(&html) {
            Ok(bytes) => {
                if let Err(e) = fs::write(&cache_file, &bytes) {
                    Err(e.into())
                } else if let Err(e) = fs::write(&out_file, &bytes) {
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

/// Convert route ID to a filesystem-safe slug.
pub fn route_id_to_slug(route_id: &str) -> String {
    // route_id is like "routes/blog/hello" or "routes/index"
    let slug = route_id.strip_prefix("routes/").unwrap_or(route_id);
    if slug == "index" || slug.is_empty() {
        "index".to_string()
    } else {
        slug.to_string()
    }
}

/// Extract OG metadata from a prerendered HTML file.
pub fn extract_og_metadata(
    html_path: &Path,
    route_id: &str,
    _site_url: &str,
) -> anyhow::Result<(String, String, String, String)> {
    let html = fs::read_to_string(html_path)?;

    // Extract <title>
    let title = extract_meta(&html, "title")
        .or_else(|| extract_tag_content(&html, "title"))
        .unwrap_or_else(|| route_id.to_string());

    // Extract <meta name="description"> or <meta property="og:description">
    let description = extract_meta(&html, "description")
        .or_else(|| extract_meta(&html, "og:description"))
        .unwrap_or_default();

    // Extract <html lang="...">
    let locale = extract_html_lang(&html).unwrap_or_else(|| "en".to_string());

    // Determine URL path from route_id
    let url_path = route_id_to_url_path(route_id);

    Ok((title, description, locale, url_path))
}

fn extract_meta(html: &str, name: &str) -> Option<String> {
    // Try property first, then name
    for attr in &["property", "name"] {
        let pattern = format!(
            r#"<meta\s+{}=""{}"">\s+content=""([^""]*)""#,
            attr,
            regex::escape(name)
        );
        if let Ok(re) = regex::Regex::new(&pattern)
            && let Some(caps) = re.captures(html)
            && let Some(m) = caps.get(1)
        {
            return Some(m.as_str().to_string());
        }
        let pattern = format!(
            r#"<meta\s+content=""([^""]*)""\s+{}=""{}""#,
            attr,
            regex::escape(name)
        );
        if let Ok(re) = regex::Regex::new(&pattern)
            && let Some(caps) = re.captures(html)
            && let Some(m) = caps.get(1)
        {
            return Some(m.as_str().to_string());
        }
    }
    None
}

fn extract_tag_content(html: &str, tag: &str) -> Option<String> {
    let pattern = format!(r"<{tag}[^>]*>([^<]*)</{tag}>");
    if let Ok(re) = regex::Regex::new(&pattern)
        && let Some(caps) = re.captures(html)
        && let Some(m) = caps.get(1)
    {
        return Some(m.as_str().to_string());
    }
    None
}

fn extract_html_lang(html: &str) -> Option<String> {
    let pattern = r#"<html\s+[^>]*lang=""([^""]*)"""#;
    if let Ok(re) = regex::Regex::new(pattern)
        && let Some(caps) = re.captures(html)
        && let Some(m) = caps.get(1)
    {
        return Some(m.as_str().to_string());
    }
    None
}

pub fn route_id_to_url_path(route_id: &str) -> String {
    let path = route_id.strip_prefix("routes/").unwrap_or(route_id);
    if path == "index" || path.is_empty() {
        "/".to_string()
    } else {
        format!("/{path}")
    }
}

/// Interpolate the HTML template with variables.
pub fn interpolate_template(
    template: &str,
    title: &str,
    description: &str,
    cfg: &OxideConfig,
    locale: &str,
    url_path: &str,
) -> String {
    template
        .replace("{{title}}", &html_escape(title))
        .replace("{{description}}", &html_escape(description))
        .replace(
            "{{brand}}",
            &html_escape(cfg.og.brand_name.as_deref().unwrap_or("")),
        )
        .replace("{{locale}}", locale)
        .replace("{{path}}", url_path)
}

/// Build the default editorial card HTML.
pub fn build_default_og_html(
    title: &str,
    description: &str,
    cfg: &OxideConfig,
    locale: &str,
    url_path: &str,
) -> String {
    let brand = cfg.og.brand_name.as_deref().unwrap_or("");
    let accent = &cfg.og.accent_color;
    let bg = &cfg.og.background;
    let fg = &cfg.og.foreground;
    let width = cfg.og.width;
    let height = cfg.og.height;

    format!(
        r#"<!DOCTYPE html>
<html lang="{locale}">
<head>
  <meta charset="utf-8">
  <title>{title}</title>
  <style>
    @page {{ size: {width}px {height}px; margin: 0; }}
    * {{ box-sizing: border-box; margin: 0; padding: 0; }}
    html, body {{ width: {width}px; height: {height}px; }}
    .card {{
      width: 100%; height: 100%;
      background: {bg}; color: {fg};
      font-family: system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
      display: flex; flex-direction: column;
      padding: 60px 80px;
    }}
    .brand {{ font-size: 14px; font-weight: 600; letter-spacing: 0.1em; text-transform: uppercase; color: {accent}; margin-bottom: 24px; }}
    .title {{ font-size: 56px; font-weight: 700; line-height: 1.15; margin-bottom: 16px; }}
    .desc {{ font-size: 24px; line-height: 1.5; opacity: 0.8; max-width: 800px; }}
    .meta {{ margin-top: auto; display: flex; justify-content: space-between; font-size: 14px; opacity: 0.6; }}
    .locale {{ text-transform: uppercase; letter-spacing: 0.05em; }}
    .rule {{ width: 60px; height: 4px; background: {accent}; margin-bottom: 24px; }}
  </style>
</head>
<body>
  <div class="card">
    {brand_badge}
    <div class="rule"></div>
    <h1 class="title">{title}</h1>
    {desc_html}
    <div class="meta">
      <span class="locale">{locale}</span>
      <span>{url_path}</span>
    </div>
  </div>
</body>
</html>"#,
        locale = locale,
        width = width,
        height = height,
        bg = bg,
        fg = fg,
        accent = accent,
        title = html_escape(title),
        brand_badge = if brand.is_empty() {
            String::new()
        } else {
            format!("<div class=\"brand\">{}</div>", html_escape(brand))
        },
        desc_html = if description.is_empty() {
            String::new()
        } else {
            format!("<p class=\"desc\">{}</p>", html_escape(description))
        },
        url_path = url_path,
    )
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Rewrite the HTML file's OG meta tags to point to the generated image.
pub fn rewrite_html_og_tags(
    dist: &Path,
    rel: &str,
    site_url: &str,
    slug: &str,
    ext: &str,
    width: u32,
    height: u32,
) -> anyhow::Result<()> {
    let html_path = dist.join(rel);
    let mut html = fs::read_to_string(&html_path)?;

    let og_image_url = format!(
        "{}/_oxide/og/{}.{}",
        site_url.trim_end_matches('/'),
        slug,
        ext
    );

    // Replace or add og:image
    html = replace_or_add_meta(&html, "property", "og:image", &og_image_url);
    // Replace or add og:image:width
    html = replace_or_add_meta(&html, "property", "og:image:width", &width.to_string());
    // Replace or add og:image:height
    html = replace_or_add_meta(&html, "property", "og:image:height", &height.to_string());
    // Replace or add twitter:image
    html = replace_or_add_meta(&html, "name", "twitter:image", &og_image_url);

    fs::write(html_path, html)?;
    Ok(())
}

fn replace_or_add_meta(html: &str, attr: &str, name: &str, content: &str) -> String {
    let pattern = format!(
        r#"<metas+{}="{}"s+content="[^"]*""#,
        attr,
        regex::escape(name)
    );
    if let Ok(re) = regex::Regex::new(&pattern) {
        let replacement = format!(r#"<meta {attr}="{name}" content="{content}""#);
        if re.is_match(html) {
            return re.replace_all(html, replacement.as_str()).to_string();
        }
    }

    let pattern = format!(
        r#"<metas+content="[^"]*"s+{}="{}""#,
        attr,
        regex::escape(name)
    );
    if let Ok(re) = regex::Regex::new(&pattern) {
        let replacement = format!(r#"<meta content="{content}" {attr}="{name}""#);
        if re.is_match(html) {
            return re.replace_all(html, replacement.as_str()).to_string();
        }
    }

    let meta_tag = format!(r#"<meta {attr}="{name}" content="{content}">"#);
    if let Some(pos) = html.find("</head>") {
        let mut result = String::with_capacity(html.len() + meta_tag.len() + 2);
        result.push_str(&html[..pos]);
        result.push_str(
            "
  ",
        );
        result.push_str(&meta_tag);
        result.push_str(&html[pos..]);
        return result;
    }

    html.to_string()
}

/// Merge font paths from `og.font_paths`, `og.jsx_font_paths`, and auto-discovery.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_route_id_to_slug() {
        assert_eq!(route_id_to_slug("routes/index"), "index");
        assert_eq!(route_id_to_slug("routes/blog/hello"), "blog/hello");
        assert_eq!(route_id_to_slug("routes/en/legal"), "en/legal");
    }

    #[test]
    fn test_route_id_to_url_path() {
        assert_eq!(route_id_to_url_path("routes/index"), "/");
        assert_eq!(route_id_to_url_path("routes/blog/hello"), "/blog/hello");
    }

    #[test]
    fn test_html_escape() {
        assert_eq!(html_escape("Hello & <world>"), "Hello &amp; &lt;world&gt;");
        assert_eq!(html_escape("It's \"great\""), "It&#39;s &quot;great&quot;");
    }

    #[test]
    fn test_build_default_og_html() {
        use oxide_fw_config::OxideConfig;
        let cfg = OxideConfig::default();
        let html = build_default_og_html("Test Title", "Test Description", &cfg, "en", "/test");
        assert!(html.contains("Test Title"));
        assert!(html.contains("Test Description"));
        assert!(html.contains(&cfg.og.accent_color));
        assert!(html.contains(&cfg.og.background));
        assert!(html.contains(&cfg.og.foreground));
    }
}
