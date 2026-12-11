//! OG image rasterization via Takumi (spec §16.3, D19).
//!
//! `TakumiOgBackend` accepts either a neutral OG element tree as JSON or an HTML/CSS
//! template, and rasterizes it through Takumi's layout engine (Blink-derived) with
//! native font shaping. No headless browser or SVG intermediary is involved.
//!
//! # Element tree shape (legacy JSON format, still supported)
//!
//! ```json
//! {
//!   "background": "#0a0a0a",
//!   "children": [
//!     { "type": "rect", "x": 60, "y": 80, "width": 1080, "height": 4, "fill": "#ffffff" },
//!     { "type": "text", "x": 60, "y": 180, "text": "Hello, world",
//!       "font_size": 96, "font_family": "Inter", "font_weight": 700, "fill": "#ffffff" },
//!     { "type": "image", "x": 900, "y": 60, "width": 240, "height": 240,
//!       "href": "data:image/png;base64,..." }
//!   ]
//! }
//! ```
//!
//! # HTML/CSS template (preferred)
//!
//! When `template_html` is provided in `OgConfig`, it is interpolated with the
//! variables `{{title}}`, `{{description}}`, `{{brand}}`, `{{locale}}`, `{{path}}`
//! and parsed via `takumi::from_html`. This enables full CSS Flexbox/Grid layout
//! and modern typography.
//!
//! # Font handling
//!
//! Fonts are loaded once per process via a shared `Fonts` registry (`OnceLock`).
//! The registry loads fonts from `OgConfig.font_paths` (relative to project root),
//! discovers fonts in `public/fonts/` and `fonts/` if `font_paths` is empty, and
//! falls back to an embedded minimal font subset so text always renders.

use crate::{Result, err};
use blake3::Hasher;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use takumi::prelude::*;
use takumi::{from_html, render, write_image};

/// Trait for OG image backends (D19).
pub trait OgBackend: Send + Sync {
    /// Render an OG image from a JSON element tree or HTML.
    /// The default implementation in `TakumiOgBackend` handles both the legacy
    /// JSON element tree format and HTML/CSS via `render_html`.
    ///
    /// # Errors
    ///
    /// Returns `AST-OG` when the backend cannot render the tree at the
    /// requested size or encode the image.
    fn render(&self, tree: &Value, width: u32, height: u32) -> Result<Vec<u8>>;

    /// Render from HTML/CSS string (optional, for backends that support it).
    ///
    /// # Errors
    ///
    /// The default implementation always returns `AST-OG` (HTML rendering
    /// not supported by this backend); overriding backends return it when
    /// parsing or rendering fails.
    fn render_html(&self, _html: &str) -> Result<Vec<u8>> {
        Err(err(
            "AST-OG",
            "HTML rendering not supported by this backend",
        ))
    }
}

/// Takumi-based OG image renderer (D19).
pub struct TakumiOgBackend {
    fonts: Arc<Fonts>,
    width: u32,
    height: u32,
    format: OutputFormat,
}

impl TakumiOgBackend {
    /// Create a new backend with the given configuration.
    #[must_use]
    pub fn new(fonts: Arc<Fonts>, width: u32, height: u32, format: OutputFormat) -> Self {
        Self {
            fonts,
            width,
            height,
            format,
        }
    }

    /// Render using a pre-built Takumi node tree.
    ///
    /// # Errors
    ///
    /// Returns `AST-OG` when takumi rendering or image encoding fails.
    pub fn render_node(&self, node: Node) -> Result<Vec<u8>> {
        let viewport = Viewport::new((self.width, self.height));
        let options = RenderOptions::builder()
            .viewport(viewport)
            .node(node)
            .fonts(&self.fonts)
            .build();

        let image =
            render(options).map_err(|e| err("AST-OG", format!("takumi render failed: {e}")))?;

        let mut bytes = Vec::new();
        write_image(&image, &mut bytes, self.format)
            .map_err(|e| err("AST-OG", format!("takumi encode failed: {e}")))?;

        Ok(bytes)
    }

    /// Render from HTML/CSS string via `from_html`.
    ///
    /// # Errors
    ///
    /// Returns `AST-OG` when the HTML parse, takumi render, or image
    /// encoding fails.
    pub fn render_html(&self, html: &str) -> Result<Vec<u8>> {
        let viewport = Viewport::new((self.width, self.height));
        let options = FromHtmlOptions::default();

        let node = from_html(html, options)
            .map_err(|e| err("AST-OG", format!("takumi from_html failed: {e}")))?;

        let render_options = RenderOptions::builder()
            .viewport(viewport)
            .node(node)
            .fonts(&self.fonts)
            .build();

        let image = render(render_options)
            .map_err(|e| err("AST-OG", format!("takumi render failed: {e}")))?;

        let mut bytes = Vec::new();
        write_image(&image, &mut bytes, self.format)
            .map_err(|e| err("AST-OG", format!("takumi encode failed: {e}")))?;

        Ok(bytes)
    }
}

impl OgBackend for TakumiOgBackend {
    fn render(&self, tree: &serde_json::Value, width: u32, height: u32) -> Result<Vec<u8>> {
        let node = json_to_node(tree);
        let backend = TakumiOgBackend::new(self.fonts.clone(), width, height, self.format);
        backend.render_node(node)
    }

    fn render_html(&self, html: &str) -> Result<Vec<u8>> {
        TakumiOgBackend::render_html(self, html)
    }
}

/// Global font registry, initialized once per process.
static FONT_REGISTRY: OnceLock<Arc<Fonts>> = OnceLock::new();

/// Initialize the global font registry from the given font paths.
/// If `font_paths` is empty, auto-discover fonts in `public/fonts/` and `fonts/`.
/// Falls back to an embedded minimal font if no fonts are found.
pub fn init_font_registry(project_root: &Path, font_paths: &[String]) -> Arc<Fonts> {
    FONT_REGISTRY
        .get_or_init(|| Arc::new(load_fonts(project_root, font_paths)))
        .clone()
}

/// Get the global font registry, initializing with defaults if needed.
pub fn get_font_registry(project_root: &Path) -> Arc<Fonts> {
    FONT_REGISTRY
        .get_or_init(|| Arc::new(load_fonts(project_root, &[])))
        .clone()
}

/// Load fonts from the given paths or auto-discover.
fn load_fonts(project_root: &Path, font_paths: &[String]) -> Fonts {
    let mut fonts = Fonts::default();
    let mut loaded_any = false;

    // Explicit font paths from config
    for path_str in font_paths {
        let path = project_root.join(path_str);
        if path.is_file() {
            if let Ok(bytes) = std::fs::read(&path) {
                let resource = FontResource::new(bytes);
                let _ = fonts.register(resource);
                loaded_any = true;
            }
        } else if path.is_dir() {
            loaded_any |= load_fonts_from_dir(&mut fonts, &path);
        }
    }

    // Auto-discover in standard locations if no explicit paths or nothing loaded
    if font_paths.is_empty() || !loaded_any {
        for dir_name in ["public/fonts", "fonts"] {
            let dir = project_root.join(dir_name);
            if dir.is_dir() {
                loaded_any |= load_fonts_from_dir(&mut fonts, &dir);
            }
        }
    }

    // Fallback: embed a minimal font so text always renders
    if !loaded_any {
        // Minimal Latin subset (ASCII 32-126) - this is a tiny placeholder
        // In production, users should provide real fonts via font_paths
        let resource = FontResource::new(include_bytes!("../tests/fixtures/subset-fixture.ttf"));
        let _ = fonts.register(resource);
    }

    fonts
}

fn load_fonts_from_dir(fonts: &mut Fonts, dir: &Path) -> bool {
    let mut loaded = false;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(ext.as_str(), "ttf" | "otf" | "woff" | "woff2")
                    && let Ok(bytes) = std::fs::read(&path)
                {
                    let resource = FontResource::new(bytes);
                    let _ = fonts.register(resource);
                    loaded = true;
                }
            }
        }
    }
    loaded
}

/// Convert the legacy JSON element tree to a Takumi Node tree.
fn json_to_node(tree: &serde_json::Value) -> Node {
    let bg_color = tree
        .get("background")
        .and_then(|v| v.as_str())
        .unwrap_or("#0a0a0a");

    let mut children = Vec::new();

    if let Some(arr) = tree.get("children").and_then(|v| v.as_array()) {
        for child in arr {
            if let Some(node) = json_element_to_node(child) {
                children.push(node);
            }
        }
    }

    // Wrap in a container with background
    let bg = parse_color(bg_color).unwrap_or(Color::from_rgb(0x0A_0A_0A));
    Node::container(children).with_style(
        Style::default()
            .background_color(bg)
            .width(Length::Px(1200.0))
            .height(Length::Px(630.0))
            .display(Display::Flex)
            .flex_direction(FlexDirection::Column)
            .align_items(AlignItems::FlexStart)
            .justify_content(JustifyContent::FlexStart),
    )
}

fn json_element_to_node(el: &serde_json::Value) -> Option<Node> {
    let kind = el.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let x = num(el, "x", 0.0);
    let y = num(el, "y", 0.0);

    match kind {
        "rect" => {
            let w = num(el, "width", 0.0);
            let h = num(el, "height", 0.0);
            let fill = el.get("fill").and_then(|v| v.as_str()).unwrap_or("#ffffff");
            let radius = num(el, "radius", 0.0);
            let color = parse_color(fill).unwrap_or(Color::from_rgb(0xFF_FFFF));

            let mut style = Style::default()
                .width(Length::Px(w))
                .height(Length::Px(h))
                .background_color(color)
                .position(Position::Absolute)
                .left(Length::Px(x))
                .top(Length::Px(y));

            if radius > 0.0 {
                style = style.border_radius(BorderRadius::from(radius));
            }

            Some(Node::container(vec![]).with_style(style))
        }
        "text" => {
            let text = el.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let size = num(el, "font_size", 24.0);
            let family = el
                .get("font_family")
                .and_then(|v| v.as_str())
                .unwrap_or("sans-serif");
            let weight = el
                .get("font_weight")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(400);
            let weight = u16::try_from(weight).unwrap_or(400);
            let fill = el.get("fill").and_then(|v| v.as_str()).unwrap_or("#ffffff");
            let anchor = el
                .get("text_anchor")
                .and_then(|v| v.as_str())
                .unwrap_or("start");

            let color = parse_color(fill).unwrap_or(Color::from_rgb(0xFF_FFFF));
            let font_weight = match weight {
                100 => FontWeight::from(100.0),
                200 => FontWeight::from(200.0),
                300 => FontWeight::from(300.0),
                500 => FontWeight::from(500.0),
                600 => FontWeight::from(600.0),
                700 => FontWeight::from(700.0),
                800 => FontWeight::from(800.0),
                900 => FontWeight::from(900.0),
                _ => FontWeight::from(400.0),
            };

            let text_align = match anchor {
                "middle" | "center" => TextAlign::Center,
                "end" | "right" => TextAlign::End,
                _ => TextAlign::Start,
            };

            let style = Style::default()
                .font_size(Length::Px(size))
                .font_family(FontFamily::from_names(vec![family.to_string()]))
                .font_weight(font_weight)
                .color(color)
                .text_align(text_align)
                .position(Position::Absolute)
                .left(Length::Px(x))
                .top(Length::Px(y));

            Some(Node::text(text).with_style(style))
        }
        "image" => {
            let w = num(el, "width", 0.0);
            let h = num(el, "height", 0.0);
            let href = el.get("href").and_then(|v| v.as_str()).unwrap_or("");

            if href.is_empty() {
                return None;
            }

            let image_data = if let Some(b64) = href.strip_prefix("data:image/") {
                // Parse data URL
                if let Some((_, data)) = b64.split_once(',') {
                    use base64::{Engine as _, engine::general_purpose};
                    if let Ok(bytes) = general_purpose::STANDARD.decode(data) {
                        ImageData::from(bytes)
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            } else {
                // External URL - Takumi will fetch it if font-face feature is on
                ImageData::from(href.to_string())
            };

            let style = Style::default()
                .width(Length::Px(w))
                .height(Length::Px(h))
                .position(Position::Absolute)
                .left(Length::Px(x))
                .top(Length::Px(y));

            Some(Node::image(image_data).with_style(style))
        }
        _ => None, // additive: unknown types are ignored
    }
}

fn num(el: &serde_json::Value, key: &str, default: f32) -> f32 {
    // Parse via the decimal text (the oxide-fw-dev cast-avoidance shape):
    // a direct f64->f32 `as` cast is what clippy's float-cast lints refuse,
    // and every JSON number here is a short pixel dimension, so the
    // f64->text->f32 round trip is exact for realistic inputs.
    el.get(key)
        .and_then(serde_json::Value::as_f64)
        .and_then(|v| v.to_string().parse::<f32>().ok())
        .unwrap_or(default)
}

fn parse_color(s: &str) -> Option<Color> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix('#') {
        match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1].repeat(2), 16).ok()?;
                let g = u8::from_str_radix(&hex[1..2].repeat(2), 16).ok()?;
                let b = u8::from_str_radix(&hex[2..3].repeat(2), 16).ok()?;
                Some(Color::from_rgb(
                    (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b),
                ))
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some(Color::from_rgb(
                    (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b),
                ))
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                let _a = u8::from_str_radix(&hex[6..8], 16).ok()?;
                // Color doesn't support alpha in from_rgb, so we ignore alpha for now
                Some(Color::from_rgb(
                    (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b),
                ))
            }
            _ => None,
        }
    } else if let Some(rgb) = s.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = rgb.split(',').map(str::trim).collect();
        if parts.len() == 3 {
            let r = parts[0].parse::<u8>().ok()?;
            let g = parts[1].parse::<u8>().ok()?;
            let b = parts[2].parse::<u8>().ok()?;
            Some(Color::from_rgb(
                (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b),
            ))
        } else {
            None
        }
    } else if let Some(rgba) = s.strip_prefix("rgba(").and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = rgba.split(',').map(str::trim).collect();
        if parts.len() == 4 {
            let r = parts[0].parse::<u8>().ok()?;
            let g = parts[1].parse::<u8>().ok()?;
            let b = parts[2].parse::<u8>().ok()?;
            // Alpha is ignored as Color::from_rgb doesn't support it
            Some(Color::from_rgb(
                (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b),
            ))
        } else {
            None
        }
    } else {
        // Named colors - limited support
        match s.to_ascii_lowercase().as_str() {
            "white" => Some(Color::white()),
            "black" => Some(Color::black()),
            "transparent" => Some(Color::transparent()),
            _ => None,
        }
    }
}

/// Inputs to [`compute_og_cache_key`] (bundled: the field count runs past
/// clippy's argument budget, and the grouping reads better at call sites).
pub struct OgCacheKeyInput<'a> {
    /// Page title.
    pub title: &'a str,
    /// Page description.
    pub description: &'a str,
    /// Page locale.
    pub locale: &'a str,
    /// Route path the card is generated for.
    pub url_path: &'a str,
    /// Optional brand name.
    pub brand_name: Option<&'a str>,
    /// Accent color.
    pub accent_color: &'a str,
    /// Background color.
    pub background: &'a str,
    /// Foreground color.
    pub foreground: &'a str,
    /// Optional custom template HTML.
    pub template_html: Option<&'a str>,
    /// Card width in px.
    pub width: u32,
    /// Card height in px.
    pub height: u32,
    /// Output format (`png` / `webp`).
    pub format: &'a str,
    /// Font files the card renders with.
    pub font_files: &'a [PathBuf],
}

/// Compute a BLAKE3 hash for cache keying.
#[must_use]
pub fn compute_og_cache_key(input: &OgCacheKeyInput<'_>) -> String {
    let OgCacheKeyInput {
        title,
        description,
        locale,
        url_path,
        brand_name,
        accent_color,
        background,
        foreground,
        template_html,
        width,
        height,
        format,
        font_files,
    } = *input;
    let mut hasher = Hasher::new();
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
    if let Some(t) = template_html {
        hasher.update(t.as_bytes());
    }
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
    use serde_json::json;

    #[test]
    fn test_parse_color_hex() {
        assert_eq!(parse_color("#ffffff"), Some(Color::from_rgb(0xFF_FFFF)));
        assert_eq!(parse_color("#000000"), Some(Color::from_rgb(0x0000_0000)));
        assert_eq!(parse_color("#ff0000"), Some(Color::from_rgb(0x00FF_0000)));
        assert_eq!(parse_color("#f00"), Some(Color::from_rgb(0x00FF_0000)));
    }

    #[test]
    fn test_parse_color_rgb() {
        assert_eq!(
            parse_color("rgb(255, 0, 0)"),
            Some(Color::from_rgb(0x00FF_0000))
        );
        assert_eq!(
            parse_color("rgba(255, 0, 0, 0.5)"),
            Some(Color::from_rgb(0x00FF_0000))
        );
    }

    #[test]
    fn test_json_to_node_basic() {
        let tree = json!({
            "background": "#101010",
            "children": [
                {"type": "rect", "x": 40, "y": 60, "width": 800, "height": 4, "fill": "#ff0000"},
                {"type": "text", "x": 40, "y": 200, "text": "Hello & <world>", "font_size": 72, "fill": "#ffffff"}
            ]
        });
        let node = json_to_node(&tree);
        // Just verify it builds without panic
        assert!(matches!(node.kind, NodeKind::Container { children: _ }));
    }

    #[test]
    fn test_compute_og_cache_key_deterministic() {
        let input = OgCacheKeyInput {
            title: "Test Title",
            description: "Test Description",
            locale: "en",
            url_path: "/test",
            brand_name: Some("Brand"),
            accent_color: "#1D4ED8",
            background: "#F8FAFC",
            foreground: "#0F172A",
            template_html: None,
            width: 1200,
            height: 630,
            format: "png",
            font_files: &[],
        };
        let key1 = compute_og_cache_key(&input);
        let key2 = compute_og_cache_key(&input);
        assert_eq!(key1, key2);
        assert_eq!(key1.len(), 64); // BLAKE3 hex is 64 chars
    }

    #[test]
    fn test_compute_og_cache_key_changes_with_input() {
        let base = OgCacheKeyInput {
            title: "Title A",
            description: "Desc",
            locale: "en",
            url_path: "/",
            brand_name: None,
            accent_color: "#1D4ED8",
            background: "#F8FAFC",
            foreground: "#0F172A",
            template_html: None,
            width: 1200,
            height: 630,
            format: "png",
            font_files: &[],
        };
        let key1 = compute_og_cache_key(&base);
        let changed = OgCacheKeyInput {
            title: "Title B",
            ..base
        };
        let key2 = compute_og_cache_key(&changed);
        assert_ne!(key1, key2);
    }
}
