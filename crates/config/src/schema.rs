//! JSON Schema for `oxide.config.{ts,json}` (spec §19.3: "JSON Schema for
//! config").
//!
//! The schema is generated from the typed `OxideConfig` surface, so editor
//! tooling (VS Code's JSON schema support) gets accurate completion and
//! validation without the user running any code. The schema is deliberately
//! hand-shaped rather than reflected from serde because the config is
//! camelCase-renamed and has nested types with distinct default semantics —
//! writing it explicitly keeps it legible and stable across crate versions.

use crate::Result;
use serde_json::{Value, json};

/// The `$schema` URI written into the config schema file. Editors recognise
/// the `$schema` field and use this URI to fetch the schema.
pub const CONFIG_SCHEMA_URI: &str = "https://oxide.dev/schema/oxide-fw-config-v1.json";

/// Produce the JSON Schema document. Deterministic; identical bytes for a
/// given crate version (pinned by `tests/schema_stability.rs` and the
/// checked-in `schemas/oxide-fw-config.schema.json`).
#[must_use]
pub fn config_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": CONFIG_SCHEMA_URI,
        "title": "Oxide config",
        "description": "Typed configuration for an Oxide project (spec §14).",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "framework": framework_schema(),
            "routes": routes_schema(),
            "server": server_schema(),
            "render": render_schema(),
            "cache": cache_schema(),
            "images": images_schema(),
            "fonts": fonts_schema(),
            "svg": svg_schema(),
            "i18n": i18n_schema(),
            "security": security_schema(),
            "rules": rules_schema(),
            "budgets": budgets_schema(),
            "build": build_schema(),
            "adapter": {
                "type": "string",
                "enum": ["binary", "node", "static", "docker", "cloudflare", "lambda", "vercel", "netlify", "deno", "bun"],
                "description": "§18: the deploy target the build emits for; the §18 capability matrix decides what that target honours (the config-key refusal refuses a build the target cannot serve)."
            },
            "siteUrl": {
                "type": "string",
                "description": "§16.3: absolute site origin used by sitemap.xml and robots.txt."
            },
            "manifest": {
                "type": "object",
                "additionalProperties": true,
                "description": "§16.3: web app manifest (PWA). Present -> oxide build emits manifest.webmanifest + a service worker."
            },
            "sw": sw_schema(),
            "og": og_schema(),
            "imagesEndpoint": {
                "type": "object",
                "additionalProperties": true,
                "description": "S-09: on-demand image transform endpoint (GET /_oxide/image). On by default; gateable."
            },

            "experiments": experiments_schema(),
            "live": live_schema(),
            "stream": stream_schema(),
            "brownout": brownout_schema(),
            "search": search_schema(),
            "prefetch": prefetch_schema(),
            "llms": llms_schema(),
            "record": record_schema(),
            "deploy": deploy_schema(),
            "offline": offline_schema(),
            "interactionReplay": {
                "type": "boolean",
                "default": true,
                "description": "V2-F03: the pre-hydration interaction replay opt-out. Default true (flag absent = enabled): the boot capture records interactions until each island hydrates and replays them on done. false advertises interactionReplay:false in window.__oxide so boot skips startReplay. A non-boolean value fails the load (DSP-114)."
            },

            "plugins": {
                "type": "array",
                "items": { "type": "object", "additionalProperties": true },
                "description": "§15: plugin entries (native, wasm, or js)."
            },
            "modules": {
                "type": "array",
                "items": { "type": "string" },
                "description": "§15.4: distributable modules to install."
            },
            "modulesConfig": {
                "type": "object",
                "additionalProperties": { "type": "object", "additionalProperties": true },
                "description": "§V2-E06: per-module config defaults (merged from each module's `oxide.module.configDefaults` under `modules.<name>`). The key is the sanitized module name (`@scope/pkg` → `scope-pkg`)."
            },
            "extends": {
                "type": "array",
                "items": { "type": "string" },
                "description": "§14.2: shared configs to merge before this file."
            },
            "environments": {
                "type": "object",
                "additionalProperties": true,
                "description": "§14.2: per-environment Rolldown overrides (client / ssr)."
            },
            "dev": {
                "type": "object",
                "additionalProperties": true,
                "description": "§13.5: dev-server options (https, host, qr, open, proxy)."
            },
            "content": content_schema(),
            "check": check_schema(),
            "permissions": permissions_schema(),
            "static": static_schema(),
                }
    })
}

/// Schema fragment for the `check` section (extracted so
/// [`config_schema`] stays under the line-count lint; the JSON is
/// identical to the inline literal it replaced).
#[must_use]
fn check_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "typecheck": {
                "type": "string",
                "enum": ["tsgo", "oxlint", "tsrs", "tsc", "off"],
                "description": "V2-C11: the typecheck backend `oxide check` runs. `tsgo` (the default) runs `tsgo --noEmit`; `oxlint` runs `oxlint --type-aware --type-check` (it orchestrates the Go-based tsgolint — `oxide doctor` says so); `tsrs` is opt-in and experimental; `tsc` runs plain `tsc --noEmit`; `off` skips the typecheck arm. A bad spelling fails the load with CFG-CHECK."
            }
        }
    })
}

/// Schema fragment for the `permissions` section (V2-F19). The
/// per-route capability grant: `default` (allow/deny), `net`
/// (host-pattern allow-list with the `*.` label-boundary wildcard),
/// `env` (env-var-name allow-list), `fs` (fs-path-prefix allow-list).
/// `None` on a field means unrestricted; an empty array means deny-all
/// for that capability. A bad shape fails the load with `CFG-PERM`.
#[must_use]
fn permissions_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "default": {
                "type": "string",
                "enum": ["allow", "deny"],
                "description": "V2-F19: the default posture when a route declares no `permissions` block. `allow` (the v0.2 default) permits every capability; `deny` is the opt-in so an undeclared route gets no capability by default."
            },
            "net": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "V2-F19: the host-pattern allow-list for `fetch`. `null` = unrestricted; `[]` = no host. A `*.internal` pattern matches `api.internal` (label-boundary, not bare suffix)."
            },
            "env": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "V2-F19: the env-var-name allow-list for `process.env` reads. `null` = unrestricted; `[]` = no name. Names match exactly (case-sensitive)."
            },
            "fs": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "V2-F19: the fs-path-prefix allow-list for file reads. `null` = unrestricted; `[]` = no path. A `./data` entry allows `./data/anything` (prefix match, `./`-normalized)."
            }
        }
    })
}

/// Schema fragment for the `static` section (extracted so
/// [`config_schema`] stays under the line-count lint; the JSON is
/// identical to the inline literal it replaced).
#[must_use]
fn static_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "fallback": {
                "type": ["string", "null"],
                "description": "Path to a fallback HTML file emitted for dynamic routes without prerendered output (§10.5)."
            }
        }
    })
}

/// Schema fragment for the `framework` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn framework_schema() -> Value {
    json!({
    "type": "object",
    "additionalProperties": false,
    "properties": {
                "name": { "type": "string", "description": "§7: the framework adapter package the config exports (`@oxide-fw/react`, `@oxide-fw/vue`, ...)." },
                "adapter": {
                    "type": "string",
                    "enum": ["react", "vue", "svelte", "solid"],
                    "description": "§7: the component dialect the adapter compiles (the loader in `page.server.ts` stays framework-neutral)."
                },
                "compiler": { "type": "boolean", "description": "C01: the native compiler pass for the adapter. true prefers the native backend when its toolchain is healthy; the node backend is the fallback (C01 / `compilerBackend`)." },
                "compilerBackend": {
                    "type": "string",
                    "enum": ["auto", "native", "node"],
                    "description": "V2-C01 (D26): the compiler backend the precompile pass consults per file. `auto` (the default) picks a native compiler when one is compiled in and healthy and uses the Node tooling pool otherwise; `native` requires the native path and refuses with CMP-NAT-001 when no healthy backend is available; `node` always uses the pool. Overridable via `OXIDE_COMPILER_BACKEND`."
                },
                "islands": {
                    "type": "object",
                    "additionalProperties": {
                        "anyOf": [
                            { "type": "string", "description": "the island's source path, relative to the project root" },
                            {
                                "type": "object",
                                "properties": {
                                    "src": { "type": "string", "description": "the island's source path, relative to the project root" },
                                    "framework": { "type": "string", "description": "explicit framework (react | vue | svelte | solid); wins over the file extension and the first-line pragma" }
                                },
                                "required": ["src"]
                            }
                        ]
                    },
                    "description": "§10.3 islands registry: component name → source file (V2-F01: string, or { src, framework? } for a mixed-framework island). The CLI emits a synthetic __boot__ client entry that registers each island with its own framework's adapter; `<Island chunk=\"X\">` on a page resolves to X in this map."
                },
                "autoIslands": {
                    "type": "boolean",
                    "description": "V2-F02: the auto-islands gate. When true the build runs the compiler's interactivity scan over the client tree, writes .oxide/island-manifest.json and hydrates exactly the components the scanner found interactive; an explicit islands registration always wins and a pure classification is the only skip. Default false — the spec defers by default because a wrong inference silently breaks interactivity."
                }
            }
        })
}

/// Schema fragment for the `routes` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn routes_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "dir": { "type": "string", "default": "src/routes", "description": "§10.1: the route directory the scanner walks (file conventions decide the route tree)." }
        }
    })
}

/// Schema fragment for the `server` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn server_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "port": { "type": "integer", "minimum": 0, "maximum": 65535, "default": 3000, "description": "§12: the TCP port the production server binds (h1/h2; the QUIC listener follows §12.1)." },
            "host": { "type": "string", "default": "localhost", "description": "§12: the bind address of the production server." },
            "compression": {
                "type": "array",
                "items": { "type": "string", "enum": ["zstd", "br", "gzip"] },
                "description": "§12.1 step 8: the precompressed static encodings in preference order (zstd preferred, then br, then gzip; negotiated per request)."
            },
            "http3": { "type": "boolean", "default": false, "description": "§12.1: serve HTTP/3 over QUIC alongside h1/h2 (opt-in; `h3Advertise` controls the Alt-Svc header)." },
            "h3Advertise": { "type": "boolean", "default": true, "description": "§12.1 / C3: emit the `Alt-Svc: h3` header on the TLS listener. Default true when http3 is enabled; set false to keep the QUIC listener silent while browsers are not ready for it." },
            "backend": { "type": "string", "enum": ["node", "v8"], "default": "node", "description": "§12: the SSR backend — `node` (the supervised Node ≥ 24 worker pool, the production default) or `v8` (embedded V8, opt-in)." }
        }
    })
}

/// Schema fragment for the `render` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn render_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "default": {
                "type": "string",
                "enum": ["auto", "static", "isr", "dynamic", "spa", "islands"],
                "description": "§10.1: the render mode routes inherit when `page.server.ts` exports none (`auto` infers per route)."
            },
            "ppr": {
                "type": "boolean",
                "default": false,
                "description": "§10.8 partial prerendering: serve the cached static shell instantly and stream holes live"
            }
        }
    })
}

/// Schema fragment for the `cache` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn cache_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "handler": {
                "type": "object",
                "properties": {
                    "type": { "type": "string", "enum": ["memory", "disk", "redis", "s3", "http", "sharded"], "description": "§5.3: the L2 cache-handler backend the build wires (memory/disk are local; redis/s3/http are remote; sharded composes the F69 multi-plane client)." },
                    "url": { "type": "string", "description": "Remote base URL for `type: \"http\"` or `type: \"redis\"`." },
                    "bucket": { "type": "string", "description": "Bucket name for `type: \"s3\"`." },
                    "shards": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "type": { "type": "string", "enum": ["memory", "disk", "redis", "s3", "http", "sharded"], "description": "The shard's handler backend (the same enum a top-level handler speaks; nested sharded composes composites)." },
                                "url": { "type": "string", "description": "Remote base URL for a `type: \"http\"` or `type: \"redis\"` shard." },
                                "bucket": { "type": "string", "description": "Bucket name for a `type: \"s3\"` shard." }
                            },
                            "required": ["type"]
                        },
                        "description": "V2-F69 config/CLI half: the planes this node fronts — the boot resolves the array into the F69 ShardedCacheHandler (rendezvous-hashed entry routing; growth moves only the keys whose winner changed). An empty set refuses loud at the boot wire under the minted CAC-SHARD; a shard element that resolves to no remote driver (memory/disk are the local tiers) is skipped under the same code — the §11.2 degrade contract, per shard."
                    }
                },
                "required": ["type"]
            },
            "l0": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "maxSize": { "type": "string", "pattern": "^[0-9]+(kb|mb|gb)$", "default": "512mb", "description": "§5.3: the L0 in-process cache budget (`kb`/`mb`/`gb`); over-cap entries are GC'd (SPEC-5D)." },
                    "vary": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Request headers the L0 fingerprint varies on. The primary language tag of accept-language is normalized automatically."
                    },
                    "ttlSecs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "P-05: L0 freshness window in seconds (default 300)."
                    }
                }
            },
            "hotKeyTop": {
                "type": "integer",
                "minimum": 0,
                "description": "V2-F43: the §20 scrape's hot-key top window — how many labeled oxide_cache_plane_hot_key_total rows one scrape renders beside the exporter's families. Precedence: the --cache-hot-key-top flag wins, the OXIDE_CACHE_PLANE_HOT_KEY_TOP env var keeps the operator's spelling, this key is the project's baseline, the F40 default (10) answers with none set. 0 renders the bare family pair."
            },
            "coverageMetrics": {
                "type": "boolean",
                "default": false,
                "description": "V2-F46: the §20 scrape's coverage arm — the hot-key ledger's coverage exposition (the unattributed score's counter, the occupancy and bound gauges) renders beside the labeled window family when the operator opts in. Precedence: the --cache-plane-coverage flag wins, the OXIDE_CACHE_PLANE_COVERAGE env var keeps the operator's spelling, this key is the project's baseline, and the default-off shape answers byte-identically with none set (the F40 doctrine)."
            },
            "healthMetrics": {
                "type": "boolean",
                "default": false,
                "description": "V2-F48: the §20 scrape's health arm — the posture pull's F32 gauge exposition (TieredCache::health() rendered as the nine oxide_cache_plane_* gauge families: the memory tier's occupancy and cap, the disk/remote attachment flags, the tag-index pressure, the observability seam's own state) renders after the labeled window and coverage families when the operator opts in. Precedence: the --cache-plane-health flag wins, the OXIDE_CACHE_PLANE_HEALTH env var keeps the operator's spelling, this key is the project's baseline, and the default-off shape answers byte-identically with none set (the F40 doctrine)."
            },
            "postureProbePath": {
                "type": "string",
                "default": "/-/health",
                "description": "V2-F50: the F49 posture probe's surface location — the GET /-/health JSON pull (the live CacheHealth value, the F48 handoff's recorded tail). Precedence: the --cache-posture-path flag wins, the OXIDE_CACHE_POSTURE_PATH env var keeps the operator's spelling, this key is the project's baseline, and the recorded default (/-/health) answers with none set. A /-led path relocates the probe; the empty string pins the surface off (the ready-path shape); garbage degrades loudly to the recorded default."
            },
            "planeMount": {
                "type": "boolean",
                "default": false,
                "description": "V2-F59: the F57 cache plane's MOUNT — the boot composes HttpCacheService over its own tier, so the §11.2 shared plane answers /entry/, /tag/, /invalidate/ and (the tier doubling as the F58 provider) GET /health on the site's own socket; a second node's cache.handler = { type: 'http', url } points at the mount. Precedence: the --cache-plane-mount flag wins, the OXIDE_CACHE_PLANE_MOUNT env var keeps the operator's spelling, this key is the project's baseline, and the default-off shape answers byte-identically with none set (the F40 doctrine — the plane answers only where the boot opts in). Both spellings are legal: true mounts the plane, false pins it off."
            }
        }
    })
}

/// Schema fragment for the `images` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn images_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "formats": {
                "type": "array",
                "items": { "type": "string", "enum": ["avif", "webp", "jpeg", "png"] },
                "description": "§16.1: the encodings `/_oxide/image` emits, in preference order (avif via ravif)."
            },
            "avifSpeed": {
                "type": "integer",
                "minimum": 1,
                "maximum": 10,
                "default": 6,
                "description": "V2-C09: the AVIF encoder speed (ravif's `with_speed`, 1..=10 — higher is faster at lower quality; the default is 6, the documented middle rate). Validated at load (`CFG-AVIF`)."
            },
            "remotePatterns": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": { "host": { "type": "string", "description": "§16.1: a remote host the image endpoint may fetch from (the SSRF allow-list for remote images)." } },
                    "required": ["host"]
                },
                "description": "§16.1: the remote image hosts the endpoint may fetch; a host not listed is refused."
            },
            "maxConcurrency": {
                "type": "integer",
                "minimum": 1,
                "default": 4,
                "description": "§16.1: maximum concurrent rasterizations. Each transform is CPU-bound; unbounded concurrency lets a few clients saturate every core."
            },
            "maxDimension": {
                "type": "integer",
                "minimum": 1,
                "default": 8192,
                "description": "§16.1: largest accepted `w`/`h`. A user-supplied size is not trusted to allocate an arbitrarily large canvas."
            }
        }
    })
}

/// Schema fragment for the `svg` section (§V2-C07; extracted so
/// [`config_schema`] stays legible, the same shape as the `images`
/// fragment).
#[must_use]
fn svg_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "optimize": {
                "type": "boolean",
                "default": false,
                "description": "V2-C07: run the SVG optimizer over SVG documents that enter the build (imports and SVG-as-component sources). The backend is the OXVG optimiser's correctness preset behind the `svg-oxvg` feature; with the knob off (and in every feature-off build) documents ship byte-identical. Every optimizer output is held to the preservation rules — the source's `viewBox`, every `<use>`/`url(#…)`/`aria-*` referenced id, well-formed output — and a violation is refused with `AST-SVG-001`, the source kept."
            }
        }
    })
}

/// Schema fragment for the `fonts` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn fonts_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "providers": { "type": "array", "items": { "type": "string" }, "description": "§16.2: the font providers families may reference." },
            "subset": { "type": "array", "items": { "type": "string" }, "description": "§16.2 / C08: the subsetting strategy — `latin`, `unicode-range`, or the glyph-usage spelling `used` (sound only when every route is `static`; otherwise the build refuses with AST-FNT-001)." },
            "families": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "family": { "type": "string", "description": "§16.2: the CSS family name the emitted @font-face declares." },
                        "provider": { "type": "string", "description": "§16.2: the provider this family downloads from (one of `fonts.providers`)." },
                        "weights": { "type": "array", "items": { "type": "integer" }, "description": "§16.2: the weights to fetch (e.g. 400, 700)." },
                        "styles": { "type": "array", "items": { "type": "string" }, "description": "§16.2: the styles to fetch (normal, italic)." },
                        "localPaths": { "type": "array", "items": { "type": "string" }, "description": "§16.2: local font files used instead of a provider download." }
                    }
                }
            }
        }
    })
}

/// Schema fragment for the `i18n` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn i18n_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "locales": { "type": "array", "items": { "type": "string" }, "description": "§11: the locales the site serves (the route prefix follows `strategy`)." },
            "default": { "type": "string", "description": "§11: the default locale — no path prefix under `prefix-except-default`." },
            "strategy": {
                "type": "string",
                "enum": ["prefix", "prefix-except-default", "none"],
                "description": "Locale routing strategy: `prefix` (always), `prefix-except-default` (omit the default locale), `none` (no path prefix; cookie/Accept-Language only)."
            }
        }
    })
}

/// Schema fragment for the `security` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn security_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
                "sessionTtlSecs": { "type": "integer", "minimum": 60, "default": 1800, "description": "§16.6: session cookie lifetime in seconds." },
            "csp": { "type": "string", "enum": ["strict", "hash", "off", "report-only"], "description": "§S-20 / V2-E04: the Content-Security-Policy mode — `strict` (nonces), `hash`, `report-only` (the policy rides `Content-Security-Policy-Report-Only` with a `report-to` group the `/_oxide/csp-report` endpoint backs), `off`." },
            "csrf": { "type": "string", "enum": ["origin", "token", "off"], "description": "§S-20: the CSRF protection mode — `origin`, `token`, `off`." },
            "hostAllowList": { "type": "array", "items": { "type": "string" }, "description": "§S-20: the hosts the server answers for; a request with another Host is a 421 misdirected request." },
            "ssrfAllowList": { "type": "array", "items": { "type": "string" }, "description": "§S-20: the hosts server-side fetches (image endpoint, loaders) may reach." },
            "trustedProxies": { "type": "array", "items": { "type": "string" }, "description": "SEC-05 / S-10: the CIDRs whose `X-Forwarded-For` is trusted for the client IP (rate-limit keying); empty trusts no proxy." },
            "cookieKeys": { "type": "array", "items": { "type": "string" }, "description": "SEC-05 / §16.6: cookie-signing keys (32+ bytes each, first signs). Empty = derive from `.oxide/secret`." },
            "sessionKeys": {
                "type": "array",
                "items": { "type": "string" },
                "minItems": 1,
                "description": "≥32-byte base64 keys for the ChaCha20-Poly1305 session codec; first seals, all decrypt (rotation)."
            },
            "exposeCacheHeader": {
                "type": "boolean",
                "description": "S-21.3: emit the `x-oxide-fw-cache` status header. Default true."
            },
            "sri": {
                "type": "boolean",
                "default": true,
                "description": "V2-E04: emit sha384 subresource-integrity digests for every emitted client JS/CSS chunk in `client.manifest.json` (`integrity`) and stamp the boot `<script type=module>` tag with `integrity` + `crossorigin`. Default true (production builds); dev output is unaffected (the `/@boot/` virtual module has no digest)."
            },
            "trustedTypes": {
                "type": "string",
                "enum": ["off", "report", "enforce"],
                "default": "off",
                "description": "V2-E04: the Trusted Types mode. `report`/`enforce` add `require-trusted-types-for 'script'; trusted-types oxide default` to the emitted CSP — `report` rides an additional Report-Only policy, `enforce` the enforced header. The boot-side policy creation is the client half (docs/deviations.md)."
            }
        }
    })
}

/// Schema fragment for the `prefetch` section (V2-F13 — the learned
/// prefetcher's knobs; extracted so [`config_schema`] stays legible).
#[must_use]
fn prefetch_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "learned": {
                "type": "boolean",
                "default": false,
                "description": "V2-F13: the learned prefetcher. Default false: no nav graph is constructed, the data plane observes nothing and GET /_oxide/nav answers 404. true keeps the aggregate route-transition graph (route ids only, k-anonymity floor 20 observations, half-life 7 days, hourly snapshot to .oxide/nav-graph.json) and answers GET /_oxide/nav?from=<route> with the top edges as probabilities. A non-boolean value fails the load (DSP-115)."
            },
            "minProbability": {
                "type": "number",
                "minimum": 0.0,
                "maximum": 1.0,
                "default": 0.35,
                "description": "V2-F13: the client prefetcher's threshold — an edge whose /_oxide/nav probability is at or above this value gets its chunks (and, for param-free route ids, its data) prefetched after idle. Out-of-range values fail the load (DSP-115)."
            }
        }
    })
}

/// Schema fragment for the `llms` section (V2-E07 — the llms.txt emission
/// knobs; extracted so [`config_schema`] stays legible).
#[must_use]
fn llms_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "enabled": {
                "type": "boolean",
                "default": false,
                "description": "V2-E07: emit dist/llms.txt (title, summary, the included routes with their meta descriptions) and dist/llms-full.txt (the routes' text from the content collections, Markdown) at build. Default false: neither file is written. A bad include pattern fails the load (CFG-LLMS)."
            },
            "title": {
                "type": "string",
                "description": "The llms.txt H1 title. Defaults to the site name (the siteUrl host or the project directory name) when omitted."
            },
            "summary": {
                "type": "string",
                "description": "The blockquote summary under the title."
            },
            "include": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Route patterns the files cover — glob-lite: ** matches any run of segments, * within one segment ('/docs/**' = every /docs page). Empty means every prerendered page."
            }
        }
    })
}

/// Schema fragment for the `record` section (V2-F15) — the spec's union
/// shape, so editor tooling completes the word modes and the sampled
/// object alike.
#[must_use]
fn record_schema() -> Value {
    json!({
        "description": "V2-F15: the request recorder (the record-and-replay substrate). false (the default) records nothing; 'all' captures every request, 'errors' captures failed (5xx) requests, and { sample, onError } is the prod sampling shape. The key is inert at the wiring until the CLI's record/replay adoption lands. A bad spelling, an out-of-range sample or a wrong-typed knob fails the load (CFG-REC).",
        "anyOf": [
            {
                "type": "boolean",
                "enum": [false],
                "description": "`record: false` records nothing — the default (recording is opt-in)."
            },
            {
                "type": "string",
                "enum": ["all", "errors"],
                "description": "'all' captures every request; 'errors' captures failed (5xx) requests."
            },
            {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "sample": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 1,
                        "default": 0.001,
                        "description": "The fraction of healthy traffic captured (the caller rolls one uniform sample per request; the decision stays pure)."
                    },
                    "onError": {
                        "type": "boolean",
                        "default": true,
                        "description": "Capture 5xx responses regardless of the sample roll."
                    }
                }
            }
        ]
    })
}

/// Schema fragment for the `deploy` section (V2-F10) — the skew-window
/// and generation-count knobs the deploy/serving machinery reads.
#[must_use]
fn deploy_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "description": "V2-F10/F11: the deploy machinery's knobs. Wired: the serving pools boot from dist/ per generation (the F10 CLI adoption) and `oxide deploy` reads both knobs over the delta/objstore engines (F11); the engine-side default stays the plumbing default and this section is its config face. A window literal that does not parse, a zero window or a zero generation count fails the load (CFG-DEPLOY).",
        "properties": {
            "skewWindow": {
                "type": "string",
                "default": "15m",
                "description": "How long a demoted generation keeps serving after the promote — the duration grammar <n>s|m|h|d, plain integers are seconds ('15m' is the spec default). Parsed by parse_duration_secs and validated at load (CFG-DEPLOY); a zero window is refused."
            },
            "generations": {
                "type": "integer",
                "minimum": 1,
                "default": 3,
                "description": "How many past generations stay roll-back-able (the F11 releases/ retention; the spec's N=3 default). CFG-DEPLOY refuses zero."
            }
        }
    })
}

/// Schema fragment for the `offline` section (V2-F14) — the PWA
/// worker's precache breadth and the offline action outbox.
#[must_use]
fn offline_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "description": "V2-F14: the offline-first knobs. Wired: the CLI emission gate writes dist/sw.js from the produced client manifest and the boot module answers the worker's activate fan-out with a queue flush; the server-side stage the outbox's retries hit is dispatch::idem::stage_idempotency over the boot's L1 tier (the x-oxide-idem replay key — a same-key POST replays the first execution's bytes, the handler runs once; cli::idem_wire composes it into the dispatch closure and the server-fn gate). A bad precache spelling or a wrong-typed knob fails the load (CFG-OFFLINE).",
        "properties": {
            "enabled": {
                "type": "boolean",
                "default": false,
                "description": "Master switch. false (the default) installs no service worker and boots no outbox."
            },
            "precache": {
                "type": "string",
                "enum": ["routes", "all"],
                "default": "routes",
                "description": "The precache breadth: 'routes' caches the shell + the prerendered routes (the navigation-fallback surface), 'all' caches every hashed asset the client manifest carries."
            },
            "outbox": {
                "type": "boolean",
                "default": true,
                "description": "The offline action outbox (packages/core's enqueue/flush, the x-oxide-idem replay header). On inside an enabled section (the spec's example shape); false keeps the precache-only posture."
            }
        }
    })
}

/// Schema fragment for the `rules` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn rules_schema() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "object",
            "additionalProperties": true,
            "properties": {
                "source": { "type": "string", "description": "§10.4: the path pattern the native rule matches." },
                "destination": { "type": "string", "description": "§10.4: the rewrite destination (evaluated natively before the route match)." },
                "redirect": { "type": "string", "description": "§10.4: the redirect destination (mutually exclusive with `destination`)." },
                "status": { "type": "integer", "description": "§10.4: the redirect status (301/302/307/308)." },
                "priority": { "type": "string", "enum": ["low", "normal", "critical"], "default": "normal", "description": "V2-F12: the route's overload priority; low-priority routes shed at brownout level Shed, everything but critical at Emergency (DSP-113 rejects other spellings)." }
            }
        }
    })
}

/// Schema fragment for the `budgets` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn budgets_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "clientJs": { "type": "string", "description": "§21: the per-entry client JS budget (e.g. `170kb`); `oxide analyze` fails when the bundle exceeds it." },
            "routeJs": { "type": "string", "description": "§21: the per-route JS budget (e.g. `90kb`)." }
        }
    })
}

/// Schema fragment for the `build` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn build_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "target": { "type": "string", "description": "§6: the browser target the client bundle compiles for (e.g. `baseline-widely-available`)." },
            "sourcemap": { "type": "string", "enum": ["hidden", "inline", "external", "off"], "description": "§6: the sourcemap mode the client bundle emits (`hidden` ships the map without linking it)." },
            "ssrExternals": { "type": "array", "items": { "type": "string" }, "description": "§6: packages kept external in the SSR bundle and required at runtime (the CLI fills a framework default when unset)." },
            "edgeExternals": { "type": "array", "items": { "type": "string" }, "description": "§18 / D18: specifiers left external in the edge bundle. Empty by default — the Worker must be self-contained unless it declares a node-compat layer." },
            "remoteCache": { "type": "string", "description": "§5.4: remote build-cache URL (http://). Read-through on a local miss, write-back on store." },
            "writeBranches": { "type": "array", "items": { "type": "string" }, "description": "§5.4 / SPEC-5D: git branches trusted to write the shared remote cache. Default main/master + release/* when remoteCache is set." },
            "routeSearch": { "type": "boolean", "default": true, "description": "§16.5: emit the route-search index (dist/client/search-index.json). On by default when prerendered pages exist; set false for projects that do not ship a client-side search UI." }
        }
    })
}

/// Schema fragment for the `sw` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn sw_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "enabled": { "type": "boolean", "description": "§16.6: emit the service worker at build. Default true when `manifest` is present; an explicit `false` disables emission even with a manifest." },
            "offlineFallback": { "type": "string", "description": "§16.6: the offline-fallback route the worker serves for a navigation miss. Default `/offline` when the build produced that route; otherwise `/`." }
        },
        "description": "§16.6: service worker configuration. Present only when the project wants to control emission beyond the default (manifest presence)."
    })
}

/// Schema fragment for the `og` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn og_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "description": "S-09: OG image endpoint (GET /_oxide/og) and static prerender. Off by default; opt in with og.enabled = true.",
        "properties": {
            "enabled": { "type": "boolean", "default": false, "description": "Enable the OG image endpoint and/or static prerender." },
            "staticPrerender": { "type": "boolean", "default": true, "description": "Pre-generate OG images at build time for all prerendered routes. Rewrites og:image meta tags in emitted HTML. Essential for static adapter deployments." },
            "brandName": { "type": ["string", "null"], "description": "Optional brand name / eyebrow badge shown at top of card." },
            "accentColor": { "type": "string", "default": "#1D4ED8", "description": "Accent color for UI elements (rule, button, links)." },
            "background": { "type": "string", "default": "#F8FAFC", "description": "Card background color." },
            "foreground": { "type": "string", "default": "#0F172A", "description": "Card foreground/text color." },
            "fontPaths": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Font file paths relative to project root (.ttf, .otf, .woff, .woff2). If empty, auto-discovers public/fonts/ and fonts/." },
            "templateHtml": { "type": ["string", "null"], "description": "Optional HTML/CSS template with {{title}}, {{description}}, {{brand}}, {{locale}}, {{path}} variables. Rendered via takumi::from_html for full Flexbox/Grid layout." },
            "width": { "type": "integer", "minimum": 1, "default": 1200, "description": "Output image width." },
            "height": { "type": "integer", "minimum": 1, "default": 630, "description": "Output image height." },
            "format": { "type": "string", "enum": ["png", "webp"], "default": "png", "description": "Output format." },
            "rateLimit": {
                "type": "object",
                "additionalProperties": false,
                "description": "A3: per-peer token-bucket limit applied before rasterization.",
                "properties": {
                    "max": { "type": "integer", "minimum": 0, "default": 10, "description": "The images per window per peer before the bucket refills." },
                    "windowSecs": { "type": "integer", "minimum": 0, "default": 60, "description": "The rate-limit window length in seconds." }
                }
            },
            "jsxComponent": { "type": ["string", "null"], "description": "Path to a TSX/JSX file exporting a default React component for custom OG cards. Receives { title, description, brand, locale, path, width, height, config }. Takes precedence over templateHtml when useJsx is true." },
            "useJsx": { "type": "boolean", "default": false, "description": "Whether to use the JSX component (defaults to true if jsxComponent is set)." },
            "tailwindConfig": { "type": ["string", "null"], "description": "Optional Tailwind config path for custom theme (e.g., \"tailwind.config.js\"). If set, Tailwind classes in JSX are compiled via the user's config." },
            "jsxFontPaths": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Additional font file paths specific to the JSX component. Merged with fontPaths and auto-discovery." }
        }
    })
}

/// Schema fragment for the `content` section (extracted so
/// [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced).
#[must_use]
fn content_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "collections": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "dir"],
                    "properties": {
                        "name": { "type": "string", "description": "§16.5: the collection name (also the static JSON index file's stem)." },
                        "dir": { "type": "string", "description": "§16.5: the content directory (Markdown + typed frontmatter) the collection maps to." },
                        "indexedFields": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "§16.5: the frontmatter fields the per-collection static JSON index includes."
                        }
                    }
                }
            }
        }
    })
}

/// Schema fragment for the `experiments` section (V2-F04, §15.4 — the
/// oneOf mirror of the internally-tagged [`StickyConfig`](crate::StickyConfig)
/// serde shape).
#[must_use]
fn experiments_schema() -> Value {
    json!({
        "type": "array",
        "description": "V2-F04 / §15.4: A/B experiments evaluated natively per request before the L0 lookup, so an experiment is a cache-key dimension (the |exp: vary suffix) instead of forcing the route dynamic. Validation (DSP-110): traffic is a 0-100 percentage and each experiment needs at least two variants. Off by default - with no experiments configured every L0 key stays byte-identical to the pre-F04 baseline.",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "traffic", "sticky", "variants"],
            "properties": {
                "id": { "type": "string", "description": "The experiment id - also the locals key and the vary-suffix name." },
                "traffic": { "type": "integer", "minimum": 0, "maximum": 100, "description": "Percentage of eligible identities in the experiment (DSP-110)." },
                "sticky": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["sticky"],
                            "properties": {
                                "sticky": { "const": "cookie" },
                                "cookieName": { "type": "string", "description": "The cookie storage key, e.g. oxide_hero." }
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["sticky"],
                            "properties": {
                                "sticky": { "const": "header" },
                                "headerName": { "type": "string", "description": "The request header storage key, e.g. x-bucket." }
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["sticky"],
                            "properties": {
                                "sticky": { "const": "ip-hash" }
                            }
                        }
                    ],
                    "description": "V2-F04: how an eligible identity sticks to its variant — a cookie, a request header, or a hash of the peer IP."
                },
                "variants": { "type": "array", "minItems": 2, "items": { "type": "string" }, "description": "Variant names, in config order (DSP-110: at least two)." },
                "routes": { "type": "array", "items": { "type": "string" }, "description": "URL-pattern prefixes the experiment applies to; empty = all routes." }
            }
        }
    })
}

/// Schema fragment for the `live` section (V2-F05 — the live-loader
/// transport knobs: hub capacity, cadence, per-IP security cap, transport).
fn live_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "description": "V2-F05: live-loader transport knobs (the SSE hub's capacity, cadence and transport). Defaults are inert - with no route opting in (page.server.ts live: true) nothing listens and no hub is constructed. Validation (DSP-111): keepaliveSeconds >= 1, maxSubscribers >= 1, maxRerunsPerSecond >= 1, perIpMax <= maxSubscribers.",
        "properties": {
            "maxSubscribers": { "type": "integer", "minimum": 1, "default": 5000, "description": "The hub's total subscriber capacity; the endpoint answers 503 + retry-after above it." },
            "debounceMs": { "type": "integer", "minimum": 0, "default": 50, "description": "Per-subscriber rerun debounce in ms." },
            "keepaliveSeconds": { "type": "integer", "minimum": 1, "default": 20, "description": "SSE keepalive ping period in seconds (DSP-111 rejects 0)." },
            "maxRerunsPerSecond": { "type": "integer", "minimum": 1, "default": 20, "description": "Per-subscriber rerun rate cap per second." },
            "perIpMax": { "type": "integer", "minimum": 1, "default": 20, "description": "Per-peer subscriber cap (security); cannot exceed maxSubscribers." },
            "transport": { "enum": ["sse", "poll"], "default": "sse", "description": "sse streams snapshots over GET /__oxide/live; poll is the serverless fallback." }
        }
    })
}

/// Schema fragment for the `stream` section (V2-F07 — the resumable-stream
/// bounds: ttl, per-stream cap, store-wide cap).
fn stream_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "description": "V2-F07: resumable-stream bounds. A streamed response marked x-oxide-stream stays replayable for the ttl at GET /__oxide/stream/<id> with Range: bytes=<n>-. Defaults are inert - the store only exists while a resumable response is being teed. Size literals use the section-14 grammar (b|kb|mb|gb|tb, plain digits are bytes). Validation (DSP-112): ttlSecs >= 1, maxBytesEach >= 1 byte, maxBytesTotal >= maxBytesEach; a bad literal fails with CFG-SIZE.",
        "properties": {
            "resume": {
                "type": "object",
                "additionalProperties": false,
                "description": "The reattach/replay bounds.",
                "properties": {
                    "ttlSecs": { "type": "integer", "minimum": 1, "default": 60, "description": "How long a buffer stays reattachable, in seconds (DSP-112 rejects 0)." },
                    "maxBytesEach": { "type": "string", "default": "4mb", "description": "Per-stream replay cap; past it the buffer loses replay and the client falls back to a fresh fetch." },
                    "maxBytesTotal": { "type": "string", "default": "256mb", "description": "Store-wide cap; the accounting evicts the oldest completed buffer first, then the oldest buffer." }
                }
            }
        }
    })
}

/// Schema fragment for the `brownout` section (V2-F12 — the governor's
/// breach ladders, the stale ceiling and the opt-in hedger).
fn brownout_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "description": "V2-F12: brownout mode. Under overload the governor degrades deliberately - stale content past the SWR window behind warning 110, low-priority routes shed with 503 + x-oxide-brownout, readiness flips to 503 at Emergency. Off by default - with enabled false no governor is constructed. Validation (DSP-113): ascending threshold ladders, a staleCeiling multiplier >= 1, hedge.afterFactor > 1.",
        "properties": {
            "enabled": { "type": "boolean", "default": false, "description": "Master switch; false keeps the request path at its pre-F12 shape." },
            "staleCeiling": { "type": "string", "default": "10x", "description": "How far past the TTL an L0 entry may serve at level Stale, as a multiplier: '10x', plain '10', or fractional '1.5x' (DSP-113 rejects < 1)." },
            "thresholds": {
                "type": "object",
                "additionalProperties": false,
                "description": "The three breach ladders; rung i is the level-(i+1) threshold, a signal at or above it breaches that level. Ladders must be ascending (DSP-113).",
                "properties": {
                    "queueWaitMs": { "type": "array", "items": { "type": "integer", "minimum": 0 }, "minItems": 3, "maxItems": 3, "default": [50, 200, 500], "description": "Pool queue-wait p99 rungs in ms (spec defaults)." },
                    "loopLagMs": { "type": "array", "items": { "type": "integer", "minimum": 0 }, "minItems": 3, "maxItems": 3, "default": [20, 100, 300], "description": "Event-loop lag rungs in ms (spec defaults)." },
                    "rssMb": { "type": "array", "items": { "type": "integer", "minimum": 0 }, "minItems": 3, "maxItems": 3, "default": [0, 0, 0], "description": "Resident-memory rungs in MiB; 0 disables the RSS gate (the spec default is never)." }
                }
            },
            "hedge": {
                "type": "object",
                "additionalProperties": false,
                "description": "The opt-in hedger: duplicate a still-running idempotent GET render after afterFactor x the route's recent p95; first response wins. Idempotency is the user's responsibility.",
                "properties": {
                    "enabled": { "type": "boolean", "default": false, "description": "Off by default." },
                    "afterFactor": { "type": "number", "exclusiveMinimum": 1, "default": 2.0, "description": "Hedge after this multiple of the recent p95 (DSP-113 rejects <= 1)." }
                }
            }
        }
    })
}

/// Schema fragment for the `search` section (V2-F09, Appendix V2.L).
/// Extracted so [`config_schema`] stays legible; the JSON is identical to
/// the inline literal it replaced.
#[must_use]
fn search_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "description": "V2-F09: the built-in search surface. Inert by default - with no collections configured nothing indexes and the §18 config-key refusal reports the surface as unconfigured. A non-empty collections list is the 'search configured' fact the refusal consults (AST-SRC-001 on a target without the Search capability); the F09 engine consumes the query knobs from this same key.",
        "properties": {
            "collections": {
                "type": "array",
                "items": { "type": "string" },
                "description": "The content collections (§16.5 names) the built-in search indexes. Empty = search not configured; a non-empty list is the §18 refusal's 'search configured' surface."
            },
            "fields": {
                "type": "object",
                "additionalProperties": false,
                "description": "Query-time field boosts (F09 defaults: title 3, body 1).",
                "properties": {
                    "title": { "type": "number", "description": "The title-field boost; title matches outrank body matches." },
                    "body": { "type": "number", "description": "The body-field boost." }
                }
            },
            "snippet": {
                "type": "integer",
                "minimum": 1,
                "description": "Snippet length in characters (F09 default: 160)."
            },
            "languages": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Index languages (F09 default: ['en'])."
            }
        }
    })
}

/// Serialize the schema as pretty JSON with a trailing newline, ready to
/// write to `.oxide/schema/config.json` or a project's committed schema file.
/// The output re-parses as JSON and is deterministic (pinned by
/// `tests/schema_stability.rs`).
///
/// # Errors
///
/// Fails with `CFG-SCHEMA` when the in-memory schema cannot be serialized
/// (`serde_json` value out of range — not reachable for this literal).
pub fn config_schema_pretty() -> Result<String> {
    let value = sort_schema_value(config_schema());
    let s = serde_json::to_string_pretty(&value)
        .map_err(|e| crate::err("CFG-SCHEMA", format!("schema serialization failed: {e}")))?;
    Ok(format!("{s}\n"))
}

/// Canonicalize a schema `Value`: every object's keys in sorted order.
///
/// `serde_json::Map` is order-flavored — with the default build objects
/// sort (`BTreeMap`), but a feature flip elsewhere in the graph (e.g.
/// `bundler`'s `--all-features` pulling `serde_json/preserve_order`) makes
/// every `json!` object in the workspace emit in insertion order instead,
/// which silently desyncs the committed artifact from the generator (the
/// byte gates in `crates/config/tests/schema_stability.rs` and
/// `crates/schema/tests/schema_tdd.rs`). Projecting through a `BTreeMap`
/// pins the emission to sorted keys under any feature unification; with
/// the default map flavor this is a no-op.
fn sort_schema_value(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .collect::<std::collections::BTreeMap<String, Value>>()
                .into_iter()
                .map(|(k, v)| (k, sort_schema_value(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(sort_schema_value).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_is_valid_json_with_expected_top_level_keys() {
        let v = config_schema();
        assert_eq!(v["type"], "object");
        let props = v["properties"].as_object().unwrap();
        for expected in [
            "framework",
            "routes",
            "server",
            "render",
            "cache",
            "images",
            "fonts",
            "i18n",
            "security",
            "rules",
            "budgets",
            "build",
            "adapter",
            "static",
            "plugins",
            "modules",
            "modulesConfig",
            "search",
            "permissions",
        ] {
            assert!(props.contains_key(expected), "missing {expected}");
        }
    }

    /// BUG-11: guard against schema drift — the keys the typed config
    /// actually deserializes must appear in the schema, or editor tooling
    /// silently rejects a valid config.
    #[test]
    fn schema_declares_the_security_and_cache_keys() {
        let v = config_schema();
        let sec = &v["properties"]["security"]["properties"];
        for k in [
            "hostAllowList",
            "ssrfAllowList",
            "trustedProxies",
            "cookieKeys",
        ] {
            assert!(sec.get(k).is_some(), "security.{k} missing from schema");
        }
        // §14.1: `cache.l0.maxSize` (nested), not a flat `l0MaxSize`.
        assert!(
            v["properties"]["cache"]["properties"]["l0"]["properties"]
                .get("maxSize")
                .is_some(),
            "cache.l0.maxSize missing"
        );
        assert!(
            v["properties"]["server"]["properties"]
                .get("backend")
                .is_some(),
            "server.backend missing"
        );
        assert!(
            v["properties"]["build"]["properties"]
                .get("ssrExternals")
                .is_some(),
            "build.ssrExternals missing"
        );
        // B-15: keys the typed config deserializes but the schema dropped.
        assert!(
            v["properties"]["cache"]["properties"]["l0"]["properties"]
                .get("vary")
                .is_some(),
            "cache.l0.vary missing"
        );
        // P-05 / S-21.3
        assert!(
            v["properties"]["cache"]["properties"]["l0"]["properties"]
                .get("ttlSecs")
                .is_some(),
            "cache.l0.ttlSecs missing"
        );
        assert!(
            sec.get("exposeCacheHeader").is_some(),
            "security.exposeCacheHeader missing"
        );
        assert!(
            sec.get("sessionKeys").is_some(),
            "security.sessionKeys missing"
        );
        assert!(
            v["properties"]["fonts"]["properties"]
                .get("families")
                .is_some(),
            "fonts.families missing"
        );
    }

    /// B-15: the schema must not carry duplicate object keys — serde's
    /// `json!` is last-wins, so a duplicated key silently drops the first
    /// (more descriptive) variant. Parse the pretty text with a
    /// duplicate-detecting pass.
    // NOTE (r8): this test inspects the serialized JSON text for duplicate
    // keys. A duplicate introduced by the `json!` macro itself (two
    // `"static":` entries in the same object literal) is collapsed by
    // `serde_json::Value`'s last-wins map semantics *before* serialization
    // — this test cannot see it. The r8 audit found exactly that: two
    // `"static":` blocks (lines 248/300) and a duplicate-guard test that
    // could never fire on them. The real fix for that class of bug is a
    // `cargo expand` / macro-level lint, tracked as a follow-up. This test
    // still guards against duplicate keys in *constructed* JSON (the
    // `serde_json::json!` macro output is not the only source).
    #[test]
    fn schema_has_no_duplicate_object_keys() {
        let text = config_schema_pretty().unwrap();
        let mut stack: Vec<Option<(String, Vec<String>)>> = Vec::new();
        let mut key: Option<String> = None;
        let mut chars = text.char_indices().peekable();
        while let Some((_, c)) = chars.next() {
            match c {
                '"' => {
                    let mut s = String::new();
                    while let Some((_, c2)) = chars.next() {
                        if c2 == '\\' {
                            if let Some((_, e)) = chars.next() {
                                s.push(e);
                            }
                        } else if c2 == '"' {
                            break;
                        } else {
                            s.push(c2);
                        }
                    }
                    // Detect `"key":` by lookahead for a colon after whitespace.
                    let la = chars.clone();
                    let mut is_key = false;
                    for (_, c3) in la {
                        if c3.is_whitespace() {
                            continue;
                        }
                        is_key = c3 == ':';
                        break;
                    }
                    if is_key {
                        key = Some(s);
                    }
                }
                ':' => {
                    if let Some(k) = key.take()
                        && let Some(Some((_, seen))) = stack.last_mut()
                    {
                        assert!(
                            !seen.contains(&k),
                            "duplicate schema key `{k}` (last-wins drops the first)"
                        );
                        seen.push(k);
                    }
                }
                '{' => stack.push(Some((String::new(), Vec::new()))),
                '}' => {
                    stack.pop();
                }
                _ => {}
            }
        }
    }

    #[test]
    fn schema_enum_contains_every_adapter() {
        let v = config_schema();
        let values: Vec<&str> = v["properties"]["adapter"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        for expected in ["binary", "node", "static", "docker", "cloudflare"] {
            assert!(values.contains(&expected), "missing {expected}");
        }
    }

    #[test]
    fn schema_is_deterministic_across_calls() {
        let a = config_schema_pretty().unwrap();
        let b = config_schema_pretty().unwrap();
        assert_eq!(a, b);
        assert!(a.ends_with('\n'));
    }

    #[test]
    fn schema_static_fallback_is_nullable_string() {
        let v = config_schema();
        let types = v["properties"]["static"]["properties"]["fallback"]["type"]
            .as_array()
            .unwrap();
        assert!(types.iter().any(|t| t == "string"));
        assert!(types.iter().any(|t| t == "null"));
    }
}
