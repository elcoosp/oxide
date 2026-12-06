// Oxide config helper (spec §14.1).
//
// `oxide.config.{ts,mjs,js}` files import `defineConfig` to get a typed
// wrapper around the config object. It's an identity function at runtime;
// its only job is to anchor the type so editors autocomplete the config
// surface and TS catches typos before they reach the CLI.
//
// Kept dependency-free so it can be imported from a bare config module
// without pulling the full `oxide` runtime (router, ODF decoder, client
// modules) into scope. The type is intentionally permissive: the CLI
// parses the config at build time, not at the TS level.

/** OG image configuration (S-09). */
export interface OgConfig {
  /** Enable the OG image endpoint and/or static prerender. */
  enabled?: boolean;
  /** Pre-generate OG images at build time for all prerendered routes. */
  staticPrerender?: boolean;
  /** Optional brand name / eyebrow badge shown at top of card. */
  brandName?: string | null;
  /** Accent color for UI elements (rule, button, links). */
  accentColor?: string;
  /** Card background color. */
  background?: string;
  /** Card foreground/text color. */
  foreground?: string;
  /** Font file paths relative to project root (.ttf, .otf, .woff, .woff2). */
  fontPaths?: string[];
  /** Optional HTML/CSS template with {{title}}, {{description}}, {{brand}}, {{locale}}, {{path}} variables. */
  templateHtml?: string | null;
  /** Output image width (default 1200). */
  width?: number;
  /** Output image height (default 630). */
  height?: number;
  /** Output format: "png" or "webp" (default "png"). */
  format?: "png" | "webp";
  /** Rate limit configuration. */
  rateLimit?: {
    /** Max renders per window per peer. */
    max?: number;
    /** Rate-limit window length in seconds. */
    windowSecs?: number;
  };
  /** Path to a TSX/JSX file exporting a default React component for custom OG cards. */
  jsxComponent?: string | null;
  /** Whether to use the JSX component (defaults to true if jsxComponent is set). */
  useJsx?: boolean;
  /** Optional Tailwind config path for custom theme. */
  tailwindConfig?: string | null;
  /** Additional font file paths specific to the JSX component. */
  jsxFontPaths?: string[];
}

/** Props passed to the custom OG card JSX component. */
export interface OgCardProps {
  /** Page title. */
  title: string;
  /** Page description. */
  description: string;
  /** Optional brand name. */
  brand?: string;
  /** Current locale. */
  locale: string;
  /** Current route path. */
  path: string;
  /** Output image width. */
  width: number;
  /** Output image height. */
  height: number;
  /** Full OG config for colors, fonts, etc. */
  config: OgConfig;
}

/** The config object shape `oxide.config.{ts,mjs,js}` exports. Kept
 *  permissive because the Rust-side schema is the source of truth; the
 *  TS type exists for editor ergonomics. Fields are optional and unknown
 *  extras are allowed. */
export interface OxideUserConfig {
  framework?: unknown
  routes?: { dir?: string; [k: string]: unknown }
  server?: Record<string, unknown>
  render?: Record<string, unknown>
  build?: Record<string, unknown>
  adapter?: string
  modules?: unknown[]
  og?: OgConfig
  [k: string]: unknown
}

/** Identity helper that anchors the config type in editors. */
export function defineConfig<T extends OxideUserConfig>(config: T): T {
  return config
}
