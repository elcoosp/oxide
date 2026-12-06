# OG Images (S-09)

Oxide can generate Open Graph images for your routes — both at build time (static prerender) and on-demand at runtime.

## Quick Start

```ts
// oxide.config.ts
import { defineConfig } from '@oxide-fw/core'

export default defineConfig({
  og: {
    enabled: true,
    staticPrerender: true,
  }
})
```

With this config, `oxide build` will:
1. Prerender all static routes
2. Generate an OG image for each route
3. Inject `<meta property="og:image" content="...">` into the HTML

The images are served from `/_oxide/og/<route-hash>.png` at runtime and from `dist/_oxide/og/<route-hash>.png` at build time.

---

## Configuration Reference

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | `boolean` | `false` | Enable the OG image endpoint (`GET /_oxide/og`) |
| `staticPrerender` | `boolean` | `false` | Generate OG images at build time for all prerendered routes |
| `brandName` | `string` | `null` | Optional brand name / eyebrow badge shown at top of card |
| `accentColor` | `string` | `#1d4ed8` | Accent color for UI elements (rule, button, links) |
| `background` | `string` | `#ffffff` | Card background color |
| `foreground` | `string` | `#0f172a` | Card foreground/text color |
| `fontPaths` | `string[]` | `[]` | Font file paths relative to project root (.ttf, .otf, .woff, .woff2) |
| `templateHtml` | `string` | `null` | Optional HTML/CSS template with `{{title}}`, `{{description}}`, `{{brand}}`, `{{locale}}`, `{{path}}` variables |
| `width` | `number` | `1200` | Output image width |
| `height` | `number` | `630` | Output image height |
| `format` | `"png" \| "webp"` | `"png"` | Output format |
| `rateLimit.max` | `number` | `10` | Max renders per window per peer |
| `rateLimit.windowSecs` | `number` | `60` | Rate-limit window length in seconds |

### Custom JSX Component (Advanced)

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `jsxComponent` | `string` | `null` | Path to a TSX/JSX file exporting a default React component |
| `useJsx` | `boolean` | `true` (if `jsxComponent` set) | Whether to use the JSX component |
| `tailwindConfig` | `string` | `null` | Optional Tailwind config path for custom theme |
| `jsxFontPaths` | `string[]` | `[]` | Additional font file paths specific to the JSX component |

---

## Default Template

When no `jsxComponent` is provided, Oxide uses a built-in template with:
- Page title (from `<title>` or route data)
- Page description (from `<meta name="description">` or route data)
- Optional brand name
- Current locale
- Route path

The template is rendered via Takumi (a pure-Rust HTML/CSS → PNG/WebP engine) with full font support.

---

## Custom JSX Components

For full control, provide a React component at `jsxComponent`:

```tsx
// src/og-card.tsx
import { OgCardProps } from '@oxide-fw/core'

export default function OgCard({ title, description, brand, locale, path, width, height, config }: OgCardProps) {
  return (
    <div
      style={{
        width,
        height,
        background: config.background,
        color: config.foreground,
        fontFamily: 'Inter, system-ui, sans-serif',
        display: 'flex',
        flexDirection: 'column',
        padding: 64,
        boxSizing: 'border-box',
      }}
    >
      {brand && (
        <div style={{ fontSize: 14, textTransform: 'uppercase', letterSpacing: '0.1em', marginBottom: 24, opacity: 0.6 }}>
          {brand}
        </div>
      )}
      <h1 style={{ fontSize: 48, lineHeight: 1.2, margin: 0, marginBottom: 24, fontWeight: 700 }}>
        {title}
      </h1>
      <p style={{ fontSize: 24, lineHeight: 1.5, margin: 0, opacity: 0.8 }}>
        {description}
      </p>
      <div style={{ marginTop: 'auto', fontSize: 16, opacity: 0.5 }}>
        {locale} · {path}
      </div>
    </div>
  )
}
```

```ts
// oxide.config.ts
export default defineConfig({
  og: {
    enabled: true,
    staticPrerender: true,
    jsxComponent: 'src/og-card.tsx',
    // Optional: custom Tailwind config
    tailwindConfig: 'tailwind.config.js',
    // Optional: additional fonts for the JSX component
    jsxFontPaths: ['fonts/custom-font.woff2'],
  }
})
```

### TypeScript Props

The component receives `OgCardProps` (from `@oxide-fw/core`):

```ts
interface OgCardProps {
  title: string
  description: string
  brand?: string
  locale: string
  path: string
  width: number
  height: number
  config: OgConfig
}
```

---

## How It Works

### Build-Time (Static Prerender)

1. `oxide build` prerenders all static routes
2. For each route, the OG generator:
   - Resolves the route's title, description, locale, path
   - If `jsxComponent`: bundles the TSX with Rolldown, evaluates in Node.js
   - Renders via Takumi (HTML/CSS → PNG/WebP)
   - Writes to `dist/_oxide/og/<blake3-hash>.png`
   - Injects `<meta property="og:image" content="/_oxide/og/<hash>.png">` into the route's HTML
3. BLAKE3 cache key includes: route data + config + JSX source hash + font file hashes
4. Cache hits on subsequent builds: ~0.2ms per image

### Runtime (On-Demand)

- Endpoint: `GET /_oxide/og?title=...&description=...&path=...&locale=...&w=1200&h=630`
- Per-peer token bucket rate limiting (configurable)
- Same rendering pipeline as build-time
- Cached in `.oxide/cache/og/<blake3-hash>.png`

### Dev Mode Hot Reload

In `oxide dev`, editing the `jsxComponent` file:
1. Clears the OG cache (`.oxide/cache/og/`)
2. Triggers a full reload
3. Next request regenerates with updated component

---

## Performance

| Scenario | Time (approx) |
|----------|---------------|
| First build (9 cards) | ~36ms |
| Second build (9 cached) | ~13ms |
| Cache hit | <0.2ms |
| Runtime first render | ~50-100ms |
| Runtime cached | <5ms |

Parallel rendering uses `rayon::par_iter()` across all routes.

---

## Font Loading

Fonts are loaded from:
1. `og.fontPaths` — global fonts for the default template
2. `og.jsxFontPaths` — additional fonts for JSX component

Both accept paths relative to project root. Supported formats: `.ttf`, `.otf`, `.woff`, `.woff2`.

Fonts are registered in a shared `OnceLock<Arc<Fonts>>` registry — loaded once, reused across all renders.

---

## Cache Invalidation

The BLAKE3 cache key is computed from:
- Route data (title, description, path, locale, width, height)
- Full `OgConfig` (serialized deterministically)
- JSX component source file hash (if `useJsx`)
- Font file content hashes

Any change to the above invalidates the cache automatically.

---

## Troubleshooting

### Images not generating
- Ensure `og.enabled: true` and `og.staticPrerender: true`
- Check that routes are actually prerendered (`render.default: "static"` or per-route `export const render = 'static'`)
- Look for `og: emitted N image(s)` in build output

### JSX component not hot-reloading
- Verify `jsxComponent` path is correct and relative to project root
- The file must be under a watched directory (automatic for `src/`)
- Check dev console for `§16.3: OG JSX component changed` log

### Fonts not loading
- Paths in `fontPaths`/`jsxFontPaths` are relative to project root
- Ensure font files exist at those paths
- Supported: `.ttf`, `.otf`, `.woff`, `.woff2`

### Rate limiting
- Default: 10 requests per 60 seconds per peer
- Adjust via `og.rateLimit.max` and `og.rateLimit.windowSecs`
- Runtime endpoint returns `429 Too Many Requests` when exceeded

---

## Migration from v0.1

If you used the old JSON element tree API:

```ts
// OLD (v0.1) - no longer supported
og: {
  template: {
    elements: [
      { type: 'text', content: '{{title}}', x: 100, y: 100 }
    ]
  }
}
```

Migrate to either:
1. **Default template**: Remove `template` — built-in card uses `{{title}}`, `{{description}}`, `{{brand}}`, `{{locale}}`, `{{path}}`
2. **Custom JSX**: Use `jsxComponent` with a React component (recommended for full control)

The JSX approach gives you:
- Full React + Tailwind power
- Type-safe props via `OgCardProps`
- Hot reload in dev
- Same caching/performance as built-in