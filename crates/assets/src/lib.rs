#![doc = include_str!("../README.md")]

//! oxide-fw-assets — CSS pipeline, images, fonts, OG, content (spec §6.6–6.7, §16, D5, D19).
//!
//! CSS: Lightning-CSS-shaped pipeline behind `CssBackend` (parse, nesting, modules,
//! prefixing, minify, source maps, browserslist targets). Images: pure-Rust default
//! backend behind `ImageBackend` (D19) — resize/encode to AVIF/WebP/JPEG/PNG with
//! `?w=&format=` queries, srcset/sizes, LQIP placeholders, intrinsic dimensions.
//! Fonts: provider fetch → subset → WOFF2 → preload + size-adjust metric overrides.
//! OG: Takumi-based rasterizer behind `TakumiOgBackend` (D19) — HTML/CSS layout with
//! native font shaping, PNG/WebP output, BLAKE3 disk cache.
#![cfg_attr(docsrs, feature(doc_cfg))]

use blake3::Hasher;
use oxide_fw_diagnostics::{Diagnostic, OxideError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

mod content;
pub mod content_collection;
pub mod content_typegen;
pub mod font_subset;
pub mod route_search;
pub use content::{
    ContentFormat, MdxCompileRequest, parse_content_entry_with_format, parse_mdx_source,
};
pub use content_collection::{
    Collection, CollectionConfig, CollectionEntry, FieldType, IndexedEntry, NativeSchema,
    SchemaKind, SearchIndex, build_search_index, check_references, scan_collection,
    search_index_to_json, validate_collection,
};
pub use route_search::{
    RouteSearchEntry, RouteSearchIndex, build_route_search_index, extract_from_html,
    route_search_index_to_json,
};
mod css;
mod font_metrics;
pub mod i18n;
pub mod image_jobs;
mod images;
mod lightningcss_backend;
mod og_backend;
pub mod svg;

pub use font_metrics::{
    FontMetric, MetricOverrides, TIMES_NEW_ROMAN, metric_overrides, read_metrics,
};
// V2-C08: the glyph-usage font-subsetting seam — the trait and its
// selection, the build-side `used` hook, the CAS key and the post-prerender
// harvest ride every build; the bundled `SkrifaSubsetter` (and the
// pre-seam helpers it wraps) need the `subset` feature.
pub use font_subset::{
    ALWAYS_NEEDED_CHARS, FontSubsetter, font_cas_key, harvest_html_codepoints,
    harvest_text_codepoints, select_subsetter, subset_used_for_build,
};
#[cfg(feature = "subset")]
#[cfg_attr(docsrs, doc(cfg(feature = "subset")))]
pub use font_subset::{SkrifaSubsetter, harvest_codepoints, subset_for_codepoints};
pub use i18n::{
    Catalog, I18nConfig, LanguageRange, href, locale_prefix, negotiate, parse_accept_language,
    strip_locale_prefix,
};
pub use image_jobs::{DirImageCas, ImageCas, ImageJobs, job_error};
pub use lightningcss_backend::LightningCssBackend;
pub use og_backend::{
    OgBackend, OgCacheKeyInput, TakumiOgBackend, compute_og_cache_key, get_font_registry,
    init_font_registry,
};
#[cfg(feature = "svg-oxvg")]
#[cfg_attr(docsrs, doc(cfg(feature = "svg-oxvg")))]
pub use svg::OxvgSvg;
pub use svg::{
    IdentitySvg, SvgOptimizer, assert_preserved, optimize_for_build, referenced_svg_ids,
    select_optimizer, svg_cas_key,
};

pub type Result<T> = std::result::Result<T, OxideError>;

pub fn err(code: &'static str, msg: impl Into<String>) -> OxideError {
    OxideError(Box::new(Diagnostic::error(code, msg)))
}

/// Asset import queries (§6.7): `?url`, `?raw`, `?inline`, `?worker`,
/// `?w=640&format=avif` image queries, SVG-as-component per adapter.
///
/// Documented: an escaped `\?` inside the path is a literal question mark (the first
/// *unescaped* `?` starts the query); bare flags (`?url`) map to empty values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssetQuery {
    pub path: String,
    pub query: BTreeMap<String, String>,
}

///
/// # Errors
///
/// Returns `AST-QUERY` when the specifier is empty or starts with `?`, or
/// when a query parameter value is malformed.
pub fn parse_asset_query(specifier: &str) -> Result<AssetQuery> {
    if specifier.is_empty() || specifier.starts_with('?') {
        return Err(err(
            "AST-QUERY",
            "asset specifier must be a non-empty path optionally followed by `?query`",
        ));
    }
    let bytes = specifier.as_bytes();
    let mut split = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'?' && bytes.get(i.wrapping_sub(1)) != Some(&b'\\') {
            split = Some(i);
            break;
        }
    }
    let (path_raw, query_str) = match split {
        Some(idx) => (&specifier[..idx], &specifier[idx + 1..]),
        None => (specifier, ""),
    };
    // Unescape `\?` → `?` in the path portion.
    let path = path_raw.replace("\\?", "?");
    let mut query = BTreeMap::new();
    for pair in query_str.split('&').filter(|p| !p.is_empty()) {
        match pair.split_once('=') {
            Some((k, v)) => {
                query.insert(k.to_string(), v.to_string());
            }
            None => {
                query.insert(pair.to_string(), String::new());
            }
        }
    }
    Ok(AssetQuery { path, query })
}

// ---------------- CSS (§6.6, D5) ----------------

/// CSS backend trait (Lightning CSS slots in; D5 isolation).
pub trait CssBackend: Send + Sync {
    ///
    /// # Errors
    ///
    /// Backend implementations return their own diagnostic codes on failure.
    fn transform(&self, input: &CssInput) -> Result<CssOutput>;
}

#[derive(Debug, Clone)]
pub struct CssInput {
    pub code: String,
    pub file: Option<String>,
    /// css | module
    pub kind: CssKind,
    pub minify: bool,
    /// browserslist targets, e.g. [`chrome 100`, `safari 15`].
    pub targets: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CssKind {
    Global,
    Module,
}

#[derive(Debug, Clone, Default)]
pub struct CssOutput {
    pub code: String,
    /// CSS modules: original local name → generated scoped name.
    pub exports: BTreeMap<String, String>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Tailwind v4 integration point (§6.6): native plugin using the Rust scanner against
/// graph-known files (no separate glob pass). This scanner extracts candidate utilities;
/// the engine itself is provided by the tailwind plugin (docs/deviations.md).
#[must_use]
pub fn scan_tailwind_candidates(sources: &[&str]) -> Vec<String> {
    css::scan_tailwind_candidates(sources)
}

// ---------------- Images (§16.1, D19) ----------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageFormat {
    Avif,
    Webp,
    Jpeg,
    Png,
}

impl ImageFormat {
    #[must_use]
    pub fn mime(&self) -> &'static str {
        match self {
            ImageFormat::Avif => "image/avif",
            ImageFormat::Webp => "image/webp",
            ImageFormat::Jpeg => "image/jpeg",
            ImageFormat::Png => "image/png",
        }
    }
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "avif" => ImageFormat::Avif,
            "webp" => ImageFormat::Webp,
            "jpeg" | "jpg" => ImageFormat::Jpeg,
            "png" => ImageFormat::Png,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ImageRequest {
    pub source: Vec<u8>,
    pub source_format: ImageFormat,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub format: ImageFormat,
    pub quality: u8,
    /// LQIP / blur placeholder (§16.1).
    pub placeholder: Option<PlaceholderKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceholderKind {
    Lqip,
    Blur,
}

#[derive(Debug, Clone)]
pub struct ImageResult {
    pub bytes: Vec<u8>,
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    /// Tiny placeholder (base64 data URI) when requested.
    pub placeholder: Option<String>,
    /// Cache key: hash(source + params).
    pub cache_key: String,
    /// Non-fatal diagnostics (e.g. `AST-WEBP` when a WebP request fell back to PNG).
    /// Additive field (Task 9): no cross-crate constructor existed.
    pub diagnostics: Vec<Diagnostic>,
}

/// `ImageBackend` trait (D19): pure-Rust default; libvips optional backend slots in.
pub trait ImageBackend: Send + Sync {
    ///
    /// # Errors
    ///
    /// Backend implementations return their own diagnostic codes on failure.
    fn process(&self, req: ImageRequest) -> Result<ImageResult>;
}

/// Default pure-Rust backend (image crate): decode, resize (triangle filter),
/// encode PNG/JPEG/WebP; AVIF encodes feature-gated (see docs/deviations.md).
/// Implementation in `images.rs`.
pub struct RustImageBackend;

/// srcset/sizes generator (§16.1): `?w=` widths → responsive candidates, ascending,
/// e.g. `"<base>?w=640 640w, <base>?w=1024 1024w"`. Deduplicated; empty → `""`.
#[must_use]
pub fn srcset(widths: &[u32], base_url: &str) -> String {
    let mut ws = widths.to_vec();
    ws.sort_unstable();
    ws.dedup();
    ws.iter()
        .map(|w| format!("{base_url}?w={w} {w}w"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `/_oxide/image` endpoint request signing (§16.1, signed URLs optional):
/// appends `s=<blake3(url||secret)[..16]>` with `&` when the URL already has a query.
#[must_use]
pub fn sign_image_url(url: &str, secret: &str) -> String {
    let mut h = Hasher::new();
    h.update(url.as_bytes());
    h.update(secret.as_bytes());
    // SEC-08: the full 64-hex digest. The old 16-hex (64-bit) prefix was
    // forgeable by birthday search; 256 bits is not.
    let sig = h.finalize().to_hex().to_string();
    if url.contains('?') {
        format!("{url}&s={sig}")
    } else {
        format!("{url}?s={sig}")
    }
}

/// §16.1 / SEC-08: verify the signature `sign_image_url` produced.
/// Constant-time compare (see [`constant_time_eq_hex`]).
#[must_use]
pub fn verify_image_signature(url: &str, secret: &str, sig: &str) -> bool {
    let mut h = Hasher::new();
    h.update(url.as_bytes());
    h.update(secret.as_bytes());
    let expected = h.finalize().to_hex().to_string();
    constant_time_eq_hex(&expected, sig)
}

/// SEC-08: constant-time hex-string compare. Length is allowed to leak (it
/// is public); the bytes are compared without an early exit.
#[must_use]
pub fn constant_time_eq_hex(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// §16.1: an `/_oxide/image` request parsed from its query string. Every
/// field is optional except `url`; the endpoint validates and defaults the
/// rest. Errors carry a stable code so a response can name the reason.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageEndpointRequest {
    /// Source path or URL. A path starting with `/` resolves under the
    /// site's public asset root; an `http(s)://` URL is checked against
    /// `ImagesConfig.remotePatterns`.
    pub url: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Output format from `?format=`. `None` means "negotiate from the
    /// request's `Accept` header" — the endpoint picks WebP/AVIF when the
    /// client supports it and falls back to the source format otherwise.
    pub format: Option<ImageFormat>,
    /// Quality 1-100; the backend clamps. `None` uses the backend default.
    pub quality: Option<u8>,
    pub placeholder: Option<PlaceholderKind>,
    /// Request signature (`?s=`). Present only when the deployment
    /// configures a signing secret.
    pub signature: Option<String>,
}

/// Parse the query string of an `/_oxide/image` request. Tolerates missing
/// `?`, duplicate keys (last wins), and percent-encoded values in `url`.
///
/// # Errors
///
/// Returns `AST-IMG-REQ` when a required query parameter is missing, empty,
/// or malformed.
pub fn parse_image_request(query: &str) -> Result<ImageEndpointRequest> {
    let mut url: Option<String> = None;
    let mut width = None;
    let mut height = None;
    let mut format = None;
    let mut quality = None;
    let mut placeholder = None;
    let mut signature = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "url" => {
                if v.is_empty() {
                    return Err(err("AST-IMG-REQ", "`url` query parameter is empty"));
                }
                url = Some(percent_decode(v)?);
            }
            "w" => {
                width =
                    Some(v.parse::<u32>().map_err(|_| {
                        err("AST-IMG-REQ", format!("`w` is not an integer: {v:?}"))
                    })?);
            }
            "h" => {
                height =
                    Some(v.parse::<u32>().map_err(|_| {
                        err("AST-IMG-REQ", format!("`h` is not an integer: {v:?}"))
                    })?);
            }
            "format" => {
                format = Some(match v.to_ascii_lowercase().as_str() {
                    "avif" => ImageFormat::Avif,
                    "webp" => ImageFormat::Webp,
                    "jpeg" | "jpg" => ImageFormat::Jpeg,
                    "png" => ImageFormat::Png,
                    other => {
                        return Err(err("AST-IMG-REQ", format!("unknown `format`: {other:?}")));
                    }
                });
            }
            "q" | "quality" => {
                let q = v
                    .parse::<u32>()
                    .map_err(|_| err("AST-IMG-REQ", format!("`q` is not an integer: {v:?}")))?;
                if q == 0 || q > 100 {
                    return Err(err("AST-IMG-REQ", format!("`q` out of range: {q}")));
                }
                quality = Some(u8::try_from(q).unwrap_or(100));
            }
            "placeholder" => {
                placeholder = Some(match v {
                    "lqip" => PlaceholderKind::Lqip,
                    "blur" => PlaceholderKind::Blur,
                    other => {
                        return Err(err(
                            "AST-IMG-REQ",
                            format!("unknown `placeholder`: {other:?}"),
                        ));
                    }
                });
            }
            "s" => signature = Some(v.to_string()),
            _ => {
                // Unknown query parameters are ignored, matching the asset
                // query convention in §6.7 (`?w=&format=` are the ones that
                // matter; anything else rides along harmlessly).
            }
        }
    }
    let url = url.ok_or_else(|| err("AST-IMG-REQ", "`url` query parameter is required"))?;
    Ok(ImageEndpointRequest {
        url,
        width,
        height,
        format,
        quality,
        placeholder,
        signature,
    })
}

/// Percent-decode a query value. `+` is treated as a literal plus (a URL in
/// the `url=` parameter carries its own encoding); only `%XX` sequences are
/// decoded. Invalid escapes are left untouched rather than erroring, which
/// keeps a hostile input from 500-ing the endpoint.
fn percent_decode(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1]);
            let lo = hex_val(bytes[i + 2]);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map_err(|_| err("AST-IMG-REQ", "`url` is not valid UTF-8"))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---------------- Fonts (§16.2) ----------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FontSpec {
    pub family: String,
    pub provider: String,
    pub weights: Vec<u32>,
    pub styles: Vec<String>,
    pub subset: Vec<String>,
    /// V2-C08: the glyph-usage harvest (§V2-C08 steps 1-2) the driver
    /// collected from the prerendered pages and the content-collection
    /// field text — the char set the `used` strategy subsets to. Ignored
    /// unless `subset` contains `"used"`; the always-needed set rides
    /// inside the seam regardless.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub used_chars: BTreeSet<char>,
    pub local_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FontBundle {
    /// WOFF2 files emitted (subset per §16.2 — pass-through in default backend).
    pub files: Vec<(String, Vec<u8>)>,
    /// @font-face CSS with preload hints + size-adjust metric overrides on fallbacks.
    pub css: String,
    /// URLs to preload (critical fonts).
    pub preload: Vec<String>,
}

/// `FontBackend` trait (D19): fontations/skrifa subsetting slots in.
pub trait FontBackend: Send + Sync {
    ///
    /// # Errors
    ///
    /// Backend implementations return their own diagnostic codes on failure.
    fn bundle(&self, spec: &FontSpec) -> Result<FontBundle>;
}

pub struct DefaultFontBackend;

/// Compute metric overrides from the first font file that parses (skrifa). WOFF2
/// input (compressed) or any parse failure returns `None`, so the caller falls back
/// to a neutral 100% face.
fn metric_overrides_for(spec: &FontSpec) -> Option<font_metrics::MetricOverrides> {
    for p in &spec.local_paths {
        if let Ok(bytes) = std::fs::read(p)
            && let Ok(m) = font_metrics::read_metrics(&bytes)
        {
            return Some(font_metrics::metric_overrides(
                m,
                font_metrics::TIMES_NEW_ROMAN,
            ));
        }
    }
    None
}

/// Metric-override fallback face (§16.2): the `@font-face` block for the
/// local Times New Roman fallback with metric overrides when the font
/// parses, neutral 100% otherwise.
fn metric_override_fallback_css(spec: &FontSpec) -> String {
    let mut css = String::new();
    // Metric-override fallback face (§16.2). The overrides are computed from
    // the target font's real hhea metrics (via skrifa) and Times New Roman's
    // canonical metrics, so the swap from web font to local fallback has
    // identical vertical metrics and no layout shift.
    css.push_str("@font-face {\n");
    let _ = writeln!(css, "  font-family: '{}-fallback';", spec.family);
    css.push_str("  src: local('Times New Roman');\n");
    match metric_overrides_for(spec) {
        Some(o) => {
            let _ = writeln!(css, "  size-adjust: {:.2}%;", o.size_adjust);
            let _ = writeln!(css, "  ascent-override: {:.2}%;", o.ascent_override);
            let _ = writeln!(css, "  descent-override: {:.2}%;", o.descent_override);
            let _ = writeln!(css, "  line-gap-override: {:.2}%;", o.line_gap_override);
        }
        None => {
            // WOFF2 (compressed) or unparseable input: keep the neutral fallback.
            css.push_str("  size-adjust: 100%;\n");
        }
    }
    css.push_str("  font-display: swap;\n");
    css.push_str("}\n");
    css
}

impl FontBackend for DefaultFontBackend {
    /// Local pass-through bundling (§16.2): files are copied verbatim
    /// (the `used` strategy subsets via the [`font_subset::FontSubsetter`]
    /// seam), one `@font-face` per weight×style with `font-display: swap`,
    /// preload = first file (the critical face), plus a `family-fallback`
    /// face with real metric overrides when the font parses.
    fn bundle(&self, spec: &FontSpec) -> Result<FontBundle> {
        // V2-C08 (steps 3-4): the `used` strategy subsets through the
        // seam with the harvest the driver supplied (`used_chars`) — the
        // always-needed set rides inside the hook, and every refusal
        // degrades to the verbatim copy (fonts are never load-bearing).
        // The other spellings (`latin`, `unicode-range`) are range
        // declarations, not glyph-usage sources: the file ships
        // byte-identical. (The retired static-list harvest subsetted to
        // the glyphs of the literal strategy strings — see
        // docs/deviations.md.)
        //
        // NOTE: layout tables (GSUB/GPOS) are DROPPED by the subset pass.
        // This is fine for Latin scripts (minimal shaping), degraded for
        // complex scripts. See `font_subset.rs` header for the full
        // rationale.
        let used = spec.subset.iter().any(|s| s == "used");
        #[cfg(not(feature = "subset"))]
        let _ = (&used, &spec.used_chars);

        let mut files = Vec::new();
        for p in &spec.local_paths {
            let bytes = std::fs::read(p).map_err(|e| {
                err(
                    "AST-FONT",
                    format!("failed to read font file {}: {e}", p.display()),
                )
            })?;
            let original_name = p.file_name().map_or_else(
                || "font.woff2".to_string(),
                |n| n.to_string_lossy().into_owned(),
            );

            // The subset output is TrueType (subsetter emits sfnt); the
            // file is renamed to `.ttf` so the CSS `format()` hint below
            // matches the actual container.
            #[cfg(feature = "subset")]
            let (name, bytes) = if used {
                match font_subset::subset_used_for_build(&bytes, &spec.used_chars, true) {
                    Some(subset) => {
                        // Preserve the original stem; change extension to .ttf.
                        let stem = std::path::Path::new(&original_name)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("font");
                        (format!("{stem}.subset.ttf"), subset)
                    }
                    None => (original_name, bytes),
                }
            } else {
                (original_name, bytes)
            };
            #[cfg(not(feature = "subset"))]
            let (name, bytes) = (original_name, bytes);

            files.push((name, bytes));
        }

        let weights: Vec<Option<u32>> = if spec.weights.is_empty() {
            vec![None]
        } else {
            spec.weights.iter().map(|w| Some(*w)).collect()
        };
        let styles: Vec<&str> = if spec.styles.is_empty() {
            vec!["normal"]
        } else {
            spec.styles.iter().map(String::as_str).collect()
        };

        let mut css = String::new();
        let mut face = 0usize;
        for weight in &weights {
            for style in &styles {
                css.push_str("@font-face {\n");
                let _ = writeln!(css, "  font-family: '{}';", spec.family);
                if let Some(w) = weight {
                    let _ = writeln!(css, "  font-weight: {w};");
                }
                let _ = writeln!(css, "  font-style: {style};");
                if !files.is_empty() {
                    let (name, _) = &files[face % files.len()];
                    // The `format()` hint must match the real container — a
                    // `.ttf` emitted with `format('woff2')` makes the browser
                    // skip the face. Derive it from the file extension and
                    // fall back to `woff2` (the spec's preferred container).
                    let fmt = match std::path::Path::new(name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_ascii_lowercase)
                        .as_deref()
                    {
                        Some("woff") => "woff",
                        Some("ttf") => "truetype",
                        Some("otf") => "opentype",
                        _ => "woff2",
                    };
                    let _ = writeln!(css, "  src: url(/fonts/{name}) format('{fmt}');");
                }
                css.push_str("  font-display: swap;\n");
                css.push_str("}\n");
                face += 1;
            }
        }
        css.push_str(&metric_override_fallback_css(spec));

        let preload = files
            .first()
            .map(|(name, _)| format!("/fonts/{name}"))
            .into_iter()
            .collect();

        Ok(FontBundle {
            files,
            css,
            preload,
        })
    }
}

// ---------------- Metadata / SEO (§16.3) ----------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Metadata {
    pub title: Option<String>,
    /// Title template, e.g. "%s · Acme".
    pub title_template: Option<String>,
    pub description: Option<String>,
    pub canonical: Option<String>,
    pub robots: Option<String>,
    pub open_graph: BTreeMap<String, String>,
    pub twitter: BTreeMap<String, String>,
    pub alternates: Vec<(String, String)>,
    pub json_ld: Vec<String>,
}

impl Metadata {
    /// Emit neutral head tags (consumed by `render::HeadTags`). Meta key convention
    /// mirrors render: `name:<n>`, `property:<p>`; `og:*` uses `property`,
    /// `twitter:*` uses `name`. The title template (`%s`) applies only when a title
    /// is set and contains `%s`.
    #[must_use]
    pub fn to_head(&self) -> crate::render_types::HeadContrib {
        let mut head = crate::render_types::HeadContrib::default();
        if let Some(t) = &self.title {
            let final_title = match &self.title_template {
                Some(tmpl) if tmpl.contains("%s") => tmpl.replacen("%s", t, 1),
                _ => t.clone(),
            };
            head.meta
                .push(("property:og:title".to_string(), final_title.clone()));
            head.title = Some(final_title);
        }
        if let Some(d) = &self.description {
            head.meta.push(("name:description".to_string(), d.clone()));
            head.meta
                .push(("property:og:description".to_string(), d.clone()));
        }
        if let Some(r) = &self.robots {
            head.meta.push(("name:robots".to_string(), r.clone()));
        }
        for (k, v) in &self.open_graph {
            head.meta.push((format!("property:og:{k}"), v.clone()));
        }
        for (k, v) in &self.twitter {
            head.meta.push((format!("name:twitter:{k}"), v.clone()));
        }
        if let Some(c) = &self.canonical {
            let mut attrs = BTreeMap::new();
            attrs.insert("href".to_string(), c.clone());
            head.links.push(("canonical".to_string(), attrs));
        }
        for (hreflang, href) in &self.alternates {
            let mut attrs = BTreeMap::new();
            attrs.insert("href".to_string(), href.clone());
            attrs.insert("hreflang".to_string(), hreflang.clone());
            head.links.push(("alternate".to_string(), attrs));
        }
        head.json_ld.clone_from(&self.json_ld);
        head
    }
}

/// Minimal mirror of `render::HeadTags` to avoid a dep cycle.
pub mod render_types {
    #[derive(Debug, Clone, Default)]
    pub struct HeadContrib {
        pub title: Option<String>,
        pub meta: Vec<(String, String)>,
        pub links: Vec<(String, std::collections::BTreeMap<String, String>)>,
        pub json_ld: Vec<String>,
    }
}

/// sitemap.xml generation (§16.3): one `<url><loc>` per URL, XML-escaped.
#[must_use]
pub fn sitemap_xml(urls: &[&str]) -> String {
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    s.push_str("<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n");
    for u in urls {
        let _ = writeln!(s, "<url><loc>{}</loc></url>", xml_escape(u));
    }
    s.push_str("</urlset>");
    s
}

/// robots.txt (§16.3): one `User-agent:`/`Disallow:` group per `(agent, rule)`,
/// optional trailing `Sitemap:` line.
///
/// With no rules the emitted file is still valid — a crawler reads an empty
/// `robots.txt` as "allow everything" — but an explicit `User-agent: *`
/// group is clearer and is what every deployment actually wants. Emit that
/// default when the caller passes no rules.
#[must_use]
pub fn robots_txt(rules: &[(&str, &str)], sitemap: Option<&str>) -> String {
    let mut s = String::new();
    if rules.is_empty() {
        s.push_str("User-agent: *\nDisallow:\n");
    } else {
        for (agent, rule) in rules {
            let _ = writeln!(s, "User-agent: {agent}\nDisallow: {rule}");
        }
    }
    if let Some(sm) = sitemap {
        let _ = writeln!(s, "Sitemap: {sm}");
    }
    s
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

// ---------------- OG images (§16.3) ----------------

/// OG image rendering via Takumi (spec §16.3, D19).
///
/// `TakumiOgBackend` renders HTML/CSS templates or legacy JSON element trees
/// through Takumi's Blink-derived layout engine with native font shaping.
/// Supports PNG and WebP output, shared font registry (`OnceLock`),
/// and BLAKE3 disk caching for incremental builds.

// ---------------- Content (§16.5) ----------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContentEntry {
    pub path: PathBuf,
    pub slug: String,
    pub frontmatter: BTreeMap<String, serde_json::Value>,
    pub body_markdown: String,
}

/// Markdown → HTML (`CommonMark` + tables via a minimal renderer; comrak slots in).
#[must_use]
pub fn markdown_to_html(md: &str) -> String {
    content::markdown_to_html(md)
}

/// Typed content collections (§16.5): Standard Schema frontmatter validation happens
/// in TS; here: parse frontmatter, slug, reference checking between entries.
///
/// # Errors
///
/// Returns `AST-FRONT` when the frontmatter block is malformed.
pub fn parse_content_entry(path: &Path, source: &str) -> Result<ContentEntry> {
    content::parse_content_entry(path, source)
}

/// Syntax highlighting at build time (§16.5): minimal token highlighter for common
/// languages (tree-sitter/syntect slot in behind the same signature).
#[must_use]
pub fn highlight(code: &str, lang: &str) -> String {
    content::highlight(code, lang)
}

#[cfg(test)]
mod tests;
