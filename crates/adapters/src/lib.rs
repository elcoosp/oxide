#![doc = include_str!("../README.md")]

//! oxide-fw-adapters — deployment adapters (spec §18).
//!
//! A deploy adapter transforms build output into a deployable artifact. The portable
//! contract is the web-standard handler `(Request) => Promise<Response>` plus the
//! manifests. Targets: binary, node, static, docker, cloudflare, lambda/vercel/netlify,
//! deno/bun. A published capability matrix states per target which features work and
//! how absent ones degrade; the build refuses a configuration that needs an unavailable
//! feature rather than failing at runtime.
//!
//! The crate's inventory:
//!
//! - [`delta`]: the V2-F11 delta-deploy engine — the object-safe
//!   [`DeployStore`] store seam (the `dir:` target's [`DirStore`] and, behind
//!   the `s3` feature, [`objstore::ObjectStoreStore`], the `s3://`/`r2://`
//!   target over `object_store`), the spec-verbatim pure [`delta::plan`], the
//!   [`delta::deploy_dir`] / [`delta::prune`] / [`delta::rollback`]
//!   orchestrators. Errors follow the workspace convention: [`OxideError`]
//!   with the `DEP-*` codes (registry: `docs/errors.toml`).
//! - [`refusal`]: the §18 build-time refusal rule and its config-key report.

use oxide_fw_diagnostics::Diagnostic;
pub use oxide_fw_diagnostics::OxideError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub mod delta;
#[cfg(feature = "s3")]
#[cfg_attr(docsrs, doc(cfg(feature = "s3")))]
pub mod objstore;
mod refusal;

pub use delta::{
    DEFAULT_SKEW_WINDOW, DeployOptions, DeployStore, DirStore, FileEntry, IMMUTABLE_PREFIXES,
    MANIFEST_NAME, MANIFEST_VERSION, POINTER_NAME, PendingDelete, Plan, PruneOptions, PruneReport,
    RELEASE_ROOT, RemoteManifest, deploy_dir, is_immutable, plan, prune, rollback, scan_dist,
};
#[cfg(feature = "s3")]
pub use objstore::{ObjectStoreStore, deploy_target_from_url};
pub use refusal::{ConfigFeatureReport, check_config};

pub type Result<T> = std::result::Result<T, OxideError>;

pub fn err(code: &'static str, msg: impl Into<String>) -> OxideError {
    OxideError(Box::new(Diagnostic::error(code, msg)))
}

/// Deploy targets (§18 table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    Binary,
    Node,
    Static,
    Docker,
    Cloudflare,
    CloudflarePages,
    Lambda,
    Vercel,
    VercelFunctions,
    Netlify,
    Deno,
    Bun,
}

impl Target {
    /// Every target, in declaration order — the capability matrix's row set
    /// (V2-F05's `every_target_declares_the_live_cell` walks this).
    pub const ALL: &'static [Target] = &[
        Target::Binary,
        Target::Node,
        Target::Static,
        Target::Docker,
        Target::Cloudflare,
        Target::CloudflarePages,
        Target::Lambda,
        Target::Vercel,
        Target::VercelFunctions,
        Target::Netlify,
        Target::Deno,
        Target::Bun,
    ];

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "binary" => Target::Binary,
            "node" => Target::Node,
            "static" => Target::Static,
            "docker" => Target::Docker,
            "cloudflare" => Target::Cloudflare,
            "cloudflare-pages" | "cfpages" => Target::CloudflarePages,
            "lambda" => Target::Lambda,
            "vercel" => Target::Vercel,
            "vercel-functions" | "vercel-fn" => Target::VercelFunctions,
            "netlify" => Target::Netlify,
            "deno" => Target::Deno,
            "bun" => Target::Bun,
            _ => return None,
        })
    }
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Target::Binary => "binary",
            Target::Node => "node",
            Target::Static => "static",
            Target::Docker => "docker",
            Target::Cloudflare => "cloudflare",
            Target::CloudflarePages => "cloudflare-pages",
            Target::Lambda => "lambda",
            Target::Vercel => "vercel",
            Target::VercelFunctions => "vercel-functions",
            Target::Netlify => "netlify",
            Target::Deno => "deno",
            Target::Bun => "bun",
        }
    }
}

/// Capabilities per target (§18 capability matrix; V2-R02).
///
/// The v0.1 declaration order is load-bearing: [`Capability::ALL`] feeds
/// [`capability_matrix`], whose `BTreeMap` iteration order is observable in
/// docs and doctor output — D39 says existing rows are never reordered, so
/// the v0.2 capabilities are APPENDED, never interleaved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Capability {
    L0Cache,
    Isr,
    Sockets,
    ImageOptimization,
    NativeRules,
    Snapshots,
    Tls,
    /// V2-F05: live loaders over SSE — holding long-lived event-stream
    /// connections to open tabs and re-running their loaders on tag
    /// revalidation. Degraded targets fall back to the `transport: 'poll'`
    /// client mode; Unsupported targets refuse `live: true` at build time
    /// (`AST-LIV-001`).
    Live,
    /// V2-R02: the v0.2 capability set. Each row is written once, here,
    /// and never edited by a later capability — adding one means adding
    /// arms to [`support`], not touching these.
    ///
    /// V2-F01: mixed-framework islands on one page. Degraded on the edge
    /// (every framework's client runtime must ship in the worker bundle).
    MixedIslands,
    /// V2-F07: resumable streams — a detached client reattaches to its
    /// in-flight stream by id. Needs a server that holds stream state.
    Resume,
    /// V2-F10: skew protection — a build-id handshake gates stale clients
    /// against a fresh deploy. Full on native (atomic deploy flip);
    /// everywhere else best-effort detection and a warning.
    Skew,
    /// V2-F11: delta deploys — upload only the chunks the previous build
    /// did not produce. Full on binary/docker/static (the operator or the
    /// CDN controls the upload); platform-managed runtimes stay full-upload
    /// with a computed delta manifest (Degraded).
    DeltaDeploy,
    /// V2-F08: native Rust server functions (`*.server.rs`). Needs a
    /// native binary — NodeLike/Static/Edge/Serverless runtimes cannot
    /// load one, and the build refuses `rustFns: true` there.
    RustFns,
    /// V2-F09: built-in search. Full on native (in-process index);
    /// Degraded where the index lives inside the Node worker or ships
    /// read-only with the bundle; Unsupported on the edge.
    Search,
    /// V2-F14: offline-first module (service-worker precache + an offline
    /// route shell). A client-side capability: every target serves it.
    Offline,
    /// V2-F12: brownout mode — shed load by admission control when the
    /// queue depth crosses the threshold. Full on native (one process
    /// owns the queue signal); Degraded on `NodeLike` (per-instance signal
    /// only); Unsupported where no server runs.
    Brownout,
    /// V2-F19: per-route capability permissions. Full on native (the
    /// binary enforces its own grant table via the `PermGuard` RAII +
    /// per-op boundary checks on `op_oxide_fetch` / `op_oxide_env_get` /
    /// `op_oxide_fs_read`, closed against detached-timer bypass by the
    /// profile-keyed isolate pool — Model 2, see
    /// `docs/decisions/F19-permissions.md`); Degraded on `NodeLike` (the
    /// worker checks the grant table, the runtime cannot sandbox — the
    /// `op_dispatch` Fetch arm emits a structured `PRM-001` warn, never
    /// a hard block, D35); Unsupported where no server runs.
    Permissions,
    /// V2-F20: attested reproducible builds — canonical manifests, SBOM,
    /// in-toto provenance, ed25519 sign/verify. Emitted at build time and
    /// verified by the client toolchain: every target carries it.
    Attestation,
    /// OG static prerender — generates OG images at build time and writes
    /// them to the static output directory. Full on all targets (build-time
    /// only, produces static assets served by any host).
    OgStaticPrerender,
}

impl Capability {
    /// Every capability, in declaration order — v0.1 first (the `BTreeMap`
    /// iteration order is observable in docs and doctor output), then the
    /// v0.2 set (V2-R02). [`capability_matrix`] folds over this, so a
    /// capability missing here is a capability missing from every row.
    pub const ALL: &'static [Capability] = &[
        Capability::L0Cache,
        Capability::Isr,
        Capability::Sockets,
        Capability::ImageOptimization,
        Capability::NativeRules,
        Capability::Snapshots,
        Capability::Tls,
        Capability::Live,
        Capability::MixedIslands,
        Capability::Resume,
        Capability::Skew,
        Capability::DeltaDeploy,
        Capability::RustFns,
        Capability::Search,
        Capability::Offline,
        Capability::Brownout,
        Capability::Permissions,
        Capability::Attestation,
        Capability::OgStaticPrerender,
    ];

    /// The kebab-case id — the stable spelling the doctor column, the
    /// `build --explain` row and the generated docs table (E11) print.
    /// Mirrors [`Target::as_str`]; the declaration order above is the
    /// print order, so the two `match`es stay aligned by construction.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Capability::L0Cache => "l0-cache",
            Capability::Isr => "isr",
            Capability::Sockets => "sockets",
            Capability::ImageOptimization => "image-optimization",
            Capability::NativeRules => "native-rules",
            Capability::Snapshots => "snapshots",
            Capability::Tls => "tls",
            Capability::Live => "live",
            Capability::MixedIslands => "mixed-islands",
            Capability::Resume => "resume",
            Capability::Skew => "skew",
            Capability::DeltaDeploy => "delta-deploy",
            Capability::RustFns => "rust-fns",
            Capability::Search => "search",
            Capability::Offline => "offline",
            Capability::Brownout => "brownout",
            Capability::Permissions => "permissions",
            Capability::Attestation => "attestation",
            Capability::OgStaticPrerender => "og-static-prerender",
        }
    }
}

/// The target classes the matrix reasons over (V2-R02): targets within a
/// class are runtime twins for capability purposes, so the support table is
/// a function of the CLASS, and a new target lands by adding one arm to
/// [`class`] — never by editing capability rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// One executable, everything native (Binary, Docker).
    Native,
    /// NodeHost-backed runtimes (Node, Deno, Bun).
    NodeLike,
    /// No runtime: CDN/build-time only (Static).
    Static,
    /// Workers: `WinterCG` edge subset (Cloudflare, Cloudflare Pages).
    Edge,
    /// Serverless platforms: remote cache, platform-managed TLS
    /// (Lambda, Vercel, Vercel Functions, Netlify).
    Serverless,
}

/// The target → class mapping (V2-R02). The exhaustive match is the
/// single place a new `Target` variant touches the matrix.
#[must_use]
fn class(t: Target) -> Class {
    match t {
        Target::Binary | Target::Docker => Class::Native,
        Target::Node | Target::Deno | Target::Bun => Class::NodeLike,
        Target::Static => Class::Static,
        Target::Cloudflare | Target::CloudflarePages => Class::Edge,
        Target::Lambda | Target::Vercel | Target::VercelFunctions | Target::Netlify => {
            Class::Serverless
        }
    }
}

/// One cell of the §18 matrix: `support(target, capability)` (V2-R02).
///
/// The match is exhaustive over `(Class, Capability)` — the compiler
/// proves every capability has a value for every target class, so adding
/// a capability means adding arms (the D39 rule), never editing existing
/// rows. The v0.1 arms are copied cell-by-cell from the fixed-size row
/// table this function replaced; `tests/matrix_v2_tdd.rs::
/// v01_rows_are_byte_identical_to_the_pre_v2_table` is the golden pin.
#[must_use]
pub fn support(t: Target, c: Capability) -> FeatureSupport {
    use Class as K;
    use FeatureSupport::{Degraded as D, Full as F, Unsupported as U};
    // One arm per capability, each with an exhaustive inner match on the
    // target class — the §V2-R02 shape ("a function of `(target class,
    // capability)`"), with both dimensions compiler-proved: the outer
    // match is exhaustive over `Capability` (a new variant is a compile
    // error until its row lands) and every inner match is exhaustive over
    // `Class` (a new target class is a compile error until every row
    // covers it). Row arms never reorder (D39); a new capability APPENDS.
    match c {
        Capability::L0Cache => match class(t) {
            K::Native | K::NodeLike => F,
            K::Static | K::Edge | K::Serverless => D,
        },
        Capability::Isr => match class(t) {
            K::Native | K::NodeLike => F,
            K::Edge | K::Serverless => D,
            K::Static => U,
        },
        Capability::Sockets => match class(t) {
            K::Native | K::NodeLike => F,
            K::Static | K::Edge | K::Serverless => U,
        },
        Capability::ImageOptimization => match class(t) {
            K::Native | K::NodeLike => F,
            K::Static | K::Serverless => D,
            K::Edge => U,
        },
        Capability::NativeRules => match class(t) {
            K::Native | K::NodeLike | K::Edge | K::Serverless => F,
            K::Static => D,
        },
        Capability::Snapshots => match class(t) {
            K::Native => F,
            K::NodeLike | K::Serverless => D,
            K::Static | K::Edge => U,
        },
        Capability::Tls => match class(t) {
            K::Native | K::NodeLike | K::Edge => F,
            K::Static | K::Serverless => U,
        },
        Capability::Live => match class(t) {
            K::Native | K::NodeLike => F,
            // V2-E09: the edge cannot hold long-lived SSE connections
            // (Workers stream responses but do not guarantee persistence), so
            // `live: true` is refused at build time for edge targets — the
            // matrix row is truthful (Unsupported), not a silent poll fallback.
            K::Serverless => D,
            K::Static | K::Edge => U,
        },
        Capability::MixedIslands => match class(t) {
            K::Native | K::NodeLike | K::Static | K::Serverless => F,
            K::Edge => D,
        },
        Capability::Resume => match class(t) {
            K::Native | K::NodeLike => F,
            K::Static | K::Edge | K::Serverless => U,
        },
        Capability::Skew => match class(t) {
            K::Native => F,
            K::NodeLike | K::Static | K::Edge | K::Serverless => D,
        },
        Capability::DeltaDeploy => match class(t) {
            K::Native | K::Static => F,
            K::NodeLike | K::Edge | K::Serverless => D,
        },
        Capability::RustFns => match class(t) {
            K::Native => F,
            K::NodeLike | K::Static | K::Edge | K::Serverless => U,
        },
        Capability::Search => match class(t) {
            K::Native => F,
            K::NodeLike | K::Static | K::Serverless => D,
            K::Edge => U,
        },
        Capability::Offline => match class(t) {
            K::Native | K::NodeLike | K::Static | K::Edge | K::Serverless => F,
        },
        Capability::Brownout => match class(t) {
            K::Native => F,
            K::NodeLike => D,
            K::Static | K::Edge | K::Serverless => U,
        },
        Capability::Permissions => match class(t) {
            K::Native => F,
            K::NodeLike => D,
            K::Static | K::Edge | K::Serverless => U,
        },
        Capability::Attestation => match class(t) {
            K::Native | K::NodeLike | K::Static | K::Edge | K::Serverless => F,
        },
        Capability::OgStaticPrerender => match class(t) {
            K::Native | K::NodeLike | K::Static | K::Edge | K::Serverless => F,
        },
    }
}

/// The capability matrix: which features work per target and how absent ones degrade.
/// The V2-R02 shape — a fold of [`support`] over [`Capability::ALL`], so the map and
/// the function can never disagree.
#[must_use]
pub fn capability_matrix(target: Target) -> BTreeMap<Capability, FeatureSupport> {
    Capability::ALL
        .iter()
        .map(|c| (*c, support(target, *c)))
        .collect()
}

/// The §18 capability matrix as a GitHub-flavored markdown table (E11's
/// generated docs table, spec §v0.2-draft E11: "`capabilities.md` from
/// `oxide_adapters::capability_matrix()`").
///
/// One row per target in [`Target::ALL`] order, one column per capability
/// in [`Capability::ALL`] order, cells `F` (full) / `D` (degraded — the
/// reason is in [`degradation`]) / `U` (unsupported — the §18 refusal
/// covers it at build time). The output is deterministic: identical bytes
/// on every call, so docs can embed it verbatim and a drift gate pin can
/// hold them together — `tests/doc_table_tdd.rs::doc_table_matches_the_function`
/// is that gate over the crate README (the E11 `doc_table_matches_matrix`
/// pin, realized at the crate-docs level).
///
/// This is pure and infallible: a fold of [`support`] over the two `ALL`
/// slices, no I/O, no allocation beyond the returned `String`.
///
/// # Examples
///
/// ```
/// use oxide_fw_adapters::{Capability, Target, capability_markdown_table};
///
/// let table = capability_markdown_table();
/// let header = table.lines().next().unwrap();
/// assert!(header.starts_with("| target | l0-cache |"));
/// assert!(header.contains("| search |"));
/// // One row per target, plus the header and the GFM separator.
/// assert_eq!(table.lines().count(), 2 + Target::ALL.len());
/// // Every data row carries one cell per capability plus the target.
/// for line in table.lines().skip(2) {
///     let cells = line.trim_matches('|').split('|').count();
///     assert_eq!(cells, Capability::ALL.len() + 1);
/// }
/// ```
#[must_use]
pub fn capability_markdown_table() -> String {
    let mut out = String::new();
    out.push_str("| target |");
    for c in Capability::ALL {
        let _ = write!(out, " {} |", c.as_str());
    }
    out.push('\n');
    out.push('|');
    for _ in 0..=Capability::ALL.len() {
        out.push_str(" --- |");
    }
    out.push('\n');
    for t in Target::ALL {
        let _ = write!(out, "| {} |", t.as_str());
        for c in Capability::ALL {
            let cell = match support(*t, *c) {
                FeatureSupport::Full => "F",
                FeatureSupport::Degraded => "D",
                FeatureSupport::Unsupported => "U",
            };
            let _ = write!(out, " {cell} |");
        }
        out.push('\n');
    }
    out
}

/// Why a [`FeatureSupport::Degraded`] cell degrades, or `None` for Full/Unsupported
/// (absence is not degradation — the refusal rule §18 covers Unsupported at build
/// time, and [`capability_matrix`] is the machine-readable source of truth).
#[must_use]
pub fn degradation(target: Target, cap: Capability) -> Option<&'static str> {
    use Capability::{
        Brownout, DeltaDeploy, ImageOptimization, Isr, L0Cache, Live, MixedIslands, NativeRules,
        Permissions, Search, Skew, Snapshots,
    };
    let reason: &str = match (target, cap) {
        (Target::Node | Target::Deno | Target::Bun, Snapshots) => {
            "no v8 startup snapshot on this runtime; cold start warmed via code cache"
        }
        (Target::Static, L0Cache) => "cache served from the CDN; no server-side L0 layer",
        (Target::Static, ImageOptimization) => {
            "build-time optimization only; no runtime /_oxide/image endpoint"
        }
        (Target::Static, NativeRules) => {
            "subset: redirects/headers via _redirects/_headers only (no rewrites/auth)"
        }
        (Target::Cloudflare | Target::CloudflarePages, L0Cache) => {
            "KV/R2-backed cache with eventually-consistent fill"
        }
        (Target::Cloudflare | Target::CloudflarePages, Isr) => {
            "ISR via stale-while-revalidate at the edge"
        }
        (Target::Lambda | Target::Vercel | Target::VercelFunctions | Target::Netlify, L0Cache) => {
            "remote cache handler; L0 is cold per instance"
        }
        (Target::Lambda | Target::Vercel | Target::VercelFunctions | Target::Netlify, Isr) => {
            "ISR via on-demand regeneration where the platform supports it"
        }
        (
            Target::Lambda | Target::Vercel | Target::VercelFunctions | Target::Netlify,
            ImageOptimization,
        ) => "build-time optimization plus the platform image service",
        (
            Target::Lambda | Target::Vercel | Target::VercelFunctions | Target::Netlify,
            Snapshots,
        ) => "snapshot-friendly cold start; isolate reuse not guaranteed",
        // V2-F05: the Live row's Degraded cells document the poll fallback.
        (Target::Lambda | Target::Vercel | Target::VercelFunctions | Target::Netlify, Live) => {
            "serverless functions cannot hold long-lived SSE connections; the client falls back to transport: 'poll'"
        }
        // V2-E09: Cloudflare Live is now Unsupported (the edge refuses
        // `live: true` at build time — see `support`), so no Degraded reason
        // arm exists for it; the §18 refusal rule covers the Unsupported cell.
        // V2-R02: the v0.2 Degraded cells (every `D` in `support` must have
        // a reason — `every_degraded_cell_documents_its_reason` pins it).
        (Target::Cloudflare | Target::CloudflarePages, MixedIslands) => {
            "every framework's client runtime ships in the worker bundle; no cross-island shared chunk"
        }
        (Target::Node | Target::Deno | Target::Bun, Skew) => {
            "the build-id handshake detects skew but the runtime cannot block a stale worker atomically"
        }
        (Target::Static, Skew) => {
            "static hosts swap files non-atomically; skew detection warns instead of blocking"
        }
        (Target::Cloudflare | Target::CloudflarePages, Skew) => {
            "edge deploys propagate gradually; skew detection warns instead of blocking"
        }
        (Target::Lambda | Target::Vercel | Target::VercelFunctions | Target::Netlify, Skew) => {
            "function versions overlap across a deploy window; skew detection warns instead of blocking"
        }
        (Target::Node | Target::Deno | Target::Bun, DeltaDeploy) => {
            "the delta manifest is computed, but the platform upload remains full"
        }
        (Target::Cloudflare | Target::CloudflarePages, DeltaDeploy) => {
            "the delta manifest is computed, but Workers upload the full bundle"
        }
        (
            Target::Lambda | Target::Vercel | Target::VercelFunctions | Target::Netlify,
            DeltaDeploy,
        ) => "the delta manifest is computed, but the platform zip upload remains full",
        (Target::Node | Target::Deno | Target::Bun, Search) => {
            "the index lives in the Node worker; memory-bound by the isolate"
        }
        (Target::Static, Search) => {
            "a prebuilt index ships with the bundle; queries are client-side"
        }
        (Target::Lambda | Target::Vercel | Target::VercelFunctions | Target::Netlify, Search) => {
            "a read-only index ships with the bundle; reindexing is a deploy"
        }
        (Target::Node | Target::Deno | Target::Bun, Brownout) => {
            "the queue-depth signal is per-instance, so admission control is local only"
        }
        (Target::Node | Target::Deno | Target::Bun, Permissions) => {
            "the worker checks the grant table; the runtime cannot sandbox a violation"
        }
        _ => return None,
    };
    Some(reason)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FeatureSupport {
    Full,
    /// Works with degraded behavior; the degradation is documented.
    Degraded,
    Unsupported,
}

/// Build output handed to adapters (from bundler manifests + prerendered routes).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuildArtifact {
    pub out_dir: PathBuf,
    pub build_id: String,
    pub client_manifest: serde_json::Value,
    pub server_manifest: serde_json::Value,
    /// Prerendered HTML pages: route id → list of output files (one per
    /// `generateParams` value for a dynamic route, §10.5).
    pub prerendered: BTreeMap<String, Vec<String>>,
    /// Path to a fallback HTML file emitted for dynamic routes without
    /// prerendered output (§10.5). When `Some`, the static target emits it as
    /// `404.html` instead of refusing the build.
    pub static_fallback: Option<String>,
    pub server_bundle: Option<PathBuf>,
}

/// Emit a deployable artifact for `target` into `out_dir` (§18).
/// Emits: manifests, `_headers`/`_redirects` for static (§10.5), Dockerfile for docker,
/// Worker entry for cloudflare, handler wrappers for serverless. Fails the build when a
/// selected feature is unavailable for the target (§18 refusal rule).
///
/// # Errors
///
/// [`OxideError`] with an `ADP-*` diagnostic when: `out_dir` cannot be
/// created (`ADP-IO`), the §18 refusal rule fires on an Unsupported
/// capability the server manifest requires (`ADP-CAP`), a static-export
/// dynamic route has no prerendered output and no fallback (`ADP-STATIC-DYN`),
/// a referenced artifact file is missing on disk (`ADP-IO`), or a generated
/// manifest cannot be serialized (`ADP-JSON`).
pub fn emit(target: Target, artifact: &BuildArtifact, out_dir: &Path) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(out_dir).map_err(|e| {
        err(
            "ADP-IO",
            format!("cannot create {}: {e}", out_dir.display()),
        )
    })?;
    check_requirements(target, artifact)?;

    let build_id = artifact.build_id.as_str();
    let mut written: Vec<PathBuf> = Vec::new();
    match target {
        Target::Binary | Target::Docker => {
            written.extend(copy_manifests(artifact, out_dir)?);
            if target == Target::Docker {
                written.push(write_file(out_dir.join("Dockerfile"), &dockerfile(false))?);
            } else {
                // Points the operator at the run command (§18: one executable).
                written.push(write_file(
                    out_dir.join("README.txt"),
                    &format!(
                        "Oxide binary target (build {build_id}).\n\n\
                         Run the compiled server with `oxide start` (or the `server` \
                         binary directly). Health endpoint: /_oxide/health (§12.2).\n",
                    ),
                )?);
            }
            // The run entrypoint is the compiled server binary (§18: one executable).
            written.push(write_deploy(out_dir, target, build_id, "server")?);
        }
        Target::Node => {
            written.push(write_file(
                out_dir.join("server.mjs"),
                &node_server_entry(build_id),
            )?);
            written.push(write_json(
                out_dir.join("package.json"),
                &serde_json::json!({
                    "name": format!("oxide-node-{build_id}"),
                    "private": true,
                    "type": "module",
                    "main": "server.mjs"
                }),
            )?);
            written.push(write_deploy(out_dir, target, build_id, "server.mjs")?);
        }
        Target::Static => {
            // §10.5 failure rule: a dynamic route without prerendered output cannot
            // be statically exported — unless `static.fallback` provides an HTML
            // file to emit as `404.html`, in which case the config accepts the
            // trade-off explicitly.
            if artifact.static_fallback.is_none()
                && let Some(routes) = route_table(&artifact.server_manifest)
            {
                for (route, row) in &routes {
                    let mode = row
                        .get("render_mode")
                        .or_else(|| row.get("renderMode"))
                        .and_then(|v| v.as_str());
                    if mode == Some("dynamic") && !artifact.prerendered.contains_key(route) {
                        return Err(err(
                            "ADP-STATIC-DYN",
                            format!(
                                "route `{route}` is `dynamic` and has no prerendered output; \
                                     static export requires prerendering or `static.fallback` (§10.5)"
                            ),
                        ));
                    }
                }
            }
            // Copy every prerendered output. The intermediate `prerendered/`
            // prefix is stripped so files land at host-ready paths
            // (`/blog/hello.html`, not `/prerendered/blog/hello.html`).
            for (route, rels) in &artifact.prerendered {
                for rel in rels {
                    let src = artifact.out_dir.join(rel);
                    let bytes = std::fs::read(&src).map_err(|e| {
                        err(
                            "ADP-IO",
                            format!(
                                "prerendered output for `{route}` missing at {}: {e}",
                                src.display()
                            ),
                        )
                    })?;
                    let host_rel = rel.strip_prefix("prerendered/").unwrap_or(rel);
                    let dst = out_dir.join(host_rel);
                    written.push(write_bytes(dst, &bytes)?);
                }
            }
            // §10.5 fallback: emit the configured HTML as 404.html.
            if let Some(fb) = &artifact.static_fallback {
                let src = artifact.out_dir.join(fb);
                let bytes = std::fs::read(&src).map_err(|e| {
                    err(
                        "ADP-IO",
                        format!("static.fallback `{fb}` missing at {}: {e}", src.display()),
                    )
                })?;
                written.push(write_bytes(out_dir.join("404.html"), &bytes)?);
            }
            // Default: security headers for every path; no redirect rules are invented.
            written.push(write_file(
                out_dir.join("_headers"),
                &emit_headers(&[("/*".to_string(), default_security_headers())]),
            )?);
            // No redirect rules by default; the file is kept (comment-only) so hosts
            // that require its presence find it.
            written.push(write_file(
                out_dir.join("_redirects"),
                "# Oxide static export: no redirects configured.\n",
            )?);
            written.push(write_deploy(out_dir, target, build_id, "index.html")?);
        }
        Target::Cloudflare => {
            // Complete Cloudflare Workers package: an ESM entry that consumes
            // the edge handler, the handler itself (WASM-accelerated when the
            // optional `edge.wasm` is present, pure-JS fallback otherwise —
            // spec §2 D18: "Core features work where Rust cannot run V8"), a
            // `_routes.json` for asset bypass, and a `wrangler.toml` that
            // wires the wasm module when present.
            written.push(write_file(
                out_dir.join("worker.js"),
                &cloudflare_worker_entry(build_id),
            )?);
            written.push(write_file(
                out_dir.join("handler.js"),
                &edge_handler_js(build_id),
            )?);
            // `_routes.json`: bypass the Worker for static assets so the CDN
            // serves them directly (Cloudflare convention).
            written.push(write_json(
                out_dir.join("_routes.json"),
                &serde_json::json!({
                    "version": 1,
                    "include": ["/*"],
                    "exclude": [
                        "/assets/*",
                        "/_oxide/health",
                        "/*.ico",
                        "/*.png",
                        "/*.svg",
                        "/*.woff2",
                    ]
                }),
            )?);
            // Does the caller supply an edge.wasm? The CLI compiles
            // `oxide-fw-core-wasm` to wasm32-unknown-unknown best-effort and adds
            // its path to the artifact when successful. Absence is normal and
            // the JS fallback covers it.
            let has_wasm = artifact.out_dir.join("edge.wasm").is_file();
            written.push(write_file(
                out_dir.join("wrangler.toml"),
                &cloudflare_wrangler_toml(build_id, has_wasm),
            )?);
            if has_wasm {
                // Copy the compiled WASM alongside the worker.
                let src = artifact.out_dir.join("edge.wasm");
                let bytes = std::fs::read(&src).map_err(|e| {
                    err(
                        "ADP-IO",
                        format!("edge.wasm missing at {}: {e}", src.display()),
                    )
                })?;
                written.push(write_bytes(out_dir.join("edge.wasm"), &bytes)?);
                // V2-E09 / P0-1c: ship the wasm-bindgen glue (`edge.js`) alongside
                // the wasm so the Worker's `init(env.EDGE)` instantiates it — the
                // payload is functional, no inert JS fallback.
                let glue = artifact.out_dir.join("edge.js");
                let glue_bytes = std::fs::read(&glue).map_err(|e| {
                    err(
                        "ADP-IO",
                        format!("edge.js glue missing at {}: {e}", glue.display()),
                    )
                })?;
                written.push(write_bytes(out_dir.join("edge.js"), &glue_bytes)?);
            }
            written.push(write_deploy(out_dir, target, build_id, "worker.js")?);
        }
        Target::CloudflarePages => {
            // Cloudflare Pages layout (§18). Pages picks up a `_worker.js`
            // at the root of the upload directory (advanced mode), a
            // `_routes.json` for asset bypass, and (optionally) a
            // `wrangler.toml` with `pages_build_output_dir`. Deploy with
            //   wrangler pages deploy <out_dir>
            // or point a Pages Git integration at the build output.
            written.push(write_file(
                out_dir.join("_worker.js"),
                &cloudflare_worker_entry(build_id),
            )?);
            written.push(write_file(
                out_dir.join("handler.js"),
                &edge_handler_js(build_id),
            )?);
            written.push(write_json(
                out_dir.join("_routes.json"),
                &serde_json::json!({
                    "version": 1,
                    "include": ["/*"],
                    "exclude": [
                        "/assets/*",
                        "/_oxide/health",
                        "/*.ico",
                        "/*.png",
                        "/*.svg",
                        "/*.woff2",
                    ]
                }),
            )?);
            let has_wasm = artifact.out_dir.join("edge.wasm").is_file();
            written.push(write_file(
                out_dir.join("wrangler.toml"),
                &cloudflare_pages_wrangler_toml(build_id, has_wasm),
            )?);
            if has_wasm {
                let src = artifact.out_dir.join("edge.wasm");
                let bytes = std::fs::read(&src).map_err(|e| {
                    err(
                        "ADP-IO",
                        format!("edge.wasm missing at {}: {e}", src.display()),
                    )
                })?;
                written.push(write_bytes(out_dir.join("edge.wasm"), &bytes)?);
                // V2-E09 / P0-1c: ship the wasm-bindgen glue alongside the wasm.
                let glue = artifact.out_dir.join("edge.js");
                let glue_bytes = std::fs::read(&glue).map_err(|e| {
                    err(
                        "ADP-IO",
                        format!("edge.js glue missing at {}: {e}", glue.display()),
                    )
                })?;
                written.push(write_bytes(out_dir.join("edge.js"), &glue_bytes)?);
            }
            written.push(write_deploy(out_dir, target, build_id, "_worker.js")?);
        }
        Target::Lambda | Target::Vercel | Target::VercelFunctions | Target::Netlify => {
            // Shared: copy the SSR bundle directory to <deploy>/server/ so
            // the handler's relative import resolves at deploy time. The
            // import path differs per target (below).
            written.extend(copy_server_bundle(artifact, out_dir)?);
            match target {
                Target::Vercel | Target::VercelFunctions => {
                    // Copy client assets (JS/CSS chunks, images, fonts) so Vercel
                    // serves them directly from the deployment bundle.
                    written.extend(copy_client_assets(artifact, out_dir)?);
                    let api_dir = out_dir.join("api");
                    std::fs::create_dir_all(&api_dir).map_err(|e| {
                        err(
                            "ADP-IO",
                            format!("cannot create {}: {e}", api_dir.display()),
                        )
                    })?;
                    written.push(write_file(
                        api_dir.join("handler.mjs"),
                        &serverless_handler(build_id, "../server/ssr/index.js"),
                    )?);
                    let cfg = if target == Target::VercelFunctions {
                        vercel_functions_json(build_id)
                    } else {
                        serde_json::json!({
                            "version": 2,
                            "rewrites": [
                                { "source": "/(.*)", "destination": "/api/handler" }
                            ]
                        })
                    };
                    written.push(write_json(out_dir.join("vercel.json"), &cfg)?);
                    written.push(write_deploy(out_dir, target, build_id, "api/handler.mjs")?);
                }
                Target::Netlify => {
                    let funcs_dir = out_dir.join("netlify").join("functions");
                    std::fs::create_dir_all(&funcs_dir).map_err(|e| {
                        err(
                            "ADP-IO",
                            format!("cannot create {}: {e}", funcs_dir.display()),
                        )
                    })?;
                    written.push(write_file(
                        funcs_dir.join("handler.mjs"),
                        &serverless_handler(build_id, "../../server/ssr/index.js"),
                    )?);
                    let toml = r#"# Oxide Netlify target (\u{a7}18). Generated by oxide-fw-adapters.
[build]
  publish = "."
  functions = "netlify/functions"

[functions]
  node_bundler = "esbuild"

[[redirects]]
  from = "/*"
  to = "/.netlify/functions/handler"
  status = 200
"#;
                    written.push(write_file(out_dir.join("netlify.toml"), toml)?);
                    written.push(write_deploy(
                        out_dir,
                        target,
                        build_id,
                        "netlify/functions/handler.mjs",
                    )?);
                }
                Target::Lambda => {
                    written.push(write_file(
                        out_dir.join("handler.mjs"),
                        &serverless_handler(build_id, "./server/ssr/index.js"),
                    )?);
                    let template = format!(
                        r#"AWSTemplateFormatVersion: "2010-09-09"
Transform: AWS::Serverless-2016-10-31
Description: Oxide Lambda handler (build {build_id})

Resources:
  OxideFunction:
    Type: AWS::Serverless::Function
    Properties:
      Runtime: nodejs20.x
      Handler: handler.handlerWrapper
      CodeUri: .
      MemorySize: 512
      Timeout: 30
      Events:
        HttpApi:
          Type: HttpApi
"#
                    );
                    written.push(write_file(out_dir.join("template.yaml"), &template)?);
                    written.push(write_deploy(out_dir, target, build_id, "handler.mjs")?);
                }
                _ => unreachable!("guarded by the outer match arm"),
            }
        }
        Target::Deno | Target::Bun => {
            written.push(write_file(
                out_dir.join("server.ts"),
                &runtime_server_ts(target, build_id),
            )?);
            if target == Target::Deno {
                // Deno Deploy picks up `deno.json`'s `deploy.entrypoint` when
                // the directory is pushed via `deployctl` or linked to a Git
                // repo. Its presence turns the artifact from a loose script
                // into a deployable Deno Deploy project (§18).
                written.push(write_file(
                    out_dir.join("deno.json"),
                    &deno_deploy_config(build_id),
                )?);
            }
            written.push(write_deploy(out_dir, target, build_id, "server.ts")?);
        }
    }
    debug_assert!(
        written.iter().all(|p| p.exists()),
        "every written file exists"
    );
    Ok(written)
}

/// §18 refusal rule: the server manifest may declare hard requirements
/// (`"requires": {"sockets": true}`); a target where the matching capability is
/// `Unsupported` fails the build instead of failing at runtime.
fn check_requirements(target: Target, artifact: &BuildArtifact) -> Result<()> {
    let Some(requires) = artifact
        .server_manifest
        .get("requires")
        .and_then(|r| r.as_object())
    else {
        return Ok(());
    };
    for (feature, wanted) in requires {
        if wanted.as_bool() != Some(true) {
            continue;
        }
        let cap = match feature.as_str() {
            "l0Cache" | "l0_cache" => Some(Capability::L0Cache),
            "isr" => Some(Capability::Isr),
            "sockets" => Some(Capability::Sockets),
            "imageOptimization" | "image_optimization" => Some(Capability::ImageOptimization),
            "nativeRules" | "native_rules" => Some(Capability::NativeRules),
            "snapshots" => Some(Capability::Snapshots),
            "tls" => Some(Capability::Tls),
            // V2-R02: the v0.2 requires keys go through the same refusal
            // rule — an Unsupported capability refuses the build, a Degraded
            // one degrades with the documented string.
            "live" => Some(Capability::Live),
            "mixedIslands" | "mixed_islands" => Some(Capability::MixedIslands),
            "resume" => Some(Capability::Resume),
            "skew" => Some(Capability::Skew),
            "deltaDeploy" | "delta_deploy" => Some(Capability::DeltaDeploy),
            "rustFns" | "rust_fns" => Some(Capability::RustFns),
            "search" => Some(Capability::Search),
            "offline" => Some(Capability::Offline),
            "brownout" => Some(Capability::Brownout),
            "permissions" => Some(Capability::Permissions),
            "attestation" => Some(Capability::Attestation),
            _ => None,
        };
        let unsupported = cap
            .and_then(|c| capability_matrix(target).get(&c).copied())
            .is_some_and(|s| s == FeatureSupport::Unsupported);
        if unsupported {
            return Err(err(
                "ADP-CAP",
                format!(
                    "target `{}` does not support `{feature}`; remove the requirement or \
                     pick another target (§18 refusal rule)",
                    target.as_str()
                ),
            ));
        }
    }
    Ok(())
}

/// The `routes` object of a server-manifest JSON value, if present.
fn route_table(
    server_manifest: &serde_json::Value,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    server_manifest
        .get("routes")
        .and_then(|r| r.as_object())
        .cloned()
}

/// Default security headers for the static export (§17.1 subset, §10.5 `_headers`).
fn default_security_headers() -> BTreeMap<String, String> {
    [
        ("X-Frame-Options", "DENY"),
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "strict-origin-when-cross-origin"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

/// Copy the bundler manifests into the deploy dir when the artifact carries them.
fn copy_manifests(artifact: &BuildArtifact, out_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for (name, value) in [
        ("client.manifest.json", &artifact.client_manifest),
        ("server.manifest.json", &artifact.server_manifest),
    ] {
        if value.is_object() {
            out.push(write_json(out_dir.join(name), value)?);
        }
    }
    Ok(out)
}

fn write_file(path: PathBuf, content: &str) -> Result<PathBuf> {
    write_bytes(path, content.as_bytes())
}

fn write_json(path: PathBuf, value: &serde_json::Value) -> Result<PathBuf> {
    let s = serde_json::to_string_pretty(value).map_err(|e| {
        err(
            "ADP-JSON",
            format!("serialize {name}: {e}", name = path.display()),
        )
    })?;
    write_file(path, &format!("{s}\n"))
}

fn write_bytes(path: PathBuf, bytes: &[u8]) -> Result<PathBuf> {
    debug_assert!(
        !bytes.is_empty(),
        "emitted files are non-empty ({})",
        path.display()
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| err("ADP-IO", format!("cannot create {}: {e}", parent.display())))?;
    }
    std::fs::write(&path, bytes)
        .map_err(|e| err("ADP-IO", format!("cannot write {}: {e}", path.display())))?;
    Ok(path)
}

fn write_deploy(out_dir: &Path, target: Target, build_id: &str, entry: &str) -> Result<PathBuf> {
    write_json(
        out_dir.join("deploy.json"),
        &serde_json::json!({
            "target": target.as_str(),
            "build_id": build_id,
            "entry": entry,
        }),
    )
}

/// Serverless wrapper: web-standard `Request → Response` calling the server bundle
/// export (§18 "Serverless: Request/Response handler").
/// Generate the serverless entry. `handler_import` is the relative path
/// from this file's location to the SSR bundle (the `server/ssr/index.js`
/// that the bundler emits). It differs per platform because the handler
/// file sits at a different depth:
///
///   * Lambda:  handler.mjs at deploy root → "./server/ssr/index.js"
///   * Vercel:  api/handler.mjs            → "../server/ssr/index.js"
///   * Netlify: netlify/functions/handler.mjs → "../../server/ssr/index.js"
///
/// The emit fn copies the bundle's whole directory to <deploy>/server/
/// so those paths resolve at deploy time.
fn serverless_handler(build_id: &str, handler_import: &str) -> String {
    // Raw string preserves the actual section sign and arrow (Rust source
    // is UTF-8) and avoids the double-escaping that the previous
    // line-continuation form required. The only escapes format! sees are
    // the `{{`/`}}` pairs that mean literal braces.
    format!(
        r#"// Oxide serverless handler (§18). build_id: {build_id}
// Web-standard Request → Response adapter; the platform drives this export.
import handler from "{handler_import}";

export default async function handlerWrapper(request) {{
  const response = await handler(request);
  return response ?? new Response("Not Found", {{ status: 404 }});
}}

export {{ handlerWrapper as fetch }};
export {{ handlerWrapper }};
"#
    )
}

/// Copy the CLI's SSR bundle directory (`dist/server/` — the bundle entry
/// plus every chunk it imports) into `<deploy>/server/`. The serverless
/// handler imports from that directory by relative path; without this copy
/// the deployed function fails at module resolution time.
///
/// The copy is recursive and preserves relative structure so the bundle's
/// internal `../routes-*.js` imports keep resolving.
fn copy_server_bundle(artifact: &BuildArtifact, out_dir: &Path) -> Result<Vec<PathBuf>> {
    let Some(bundle_path) = &artifact.server_bundle else {
        // Not an error — a caller may emit a target without a server bundle
        // (e.g. a static export). The handler file's import will fail at
        // deploy time; that's the caller's concern, not ours.
        return Ok(Vec::new());
    };

    // The bundle's parent is `dist/server/ssr/`; its parent is
    // `dist/server/`. That directory is where the bundle entry and its
    // sibling chunk files live (the bundle imports `../routes-*.js`).
    let Some(ssr_dir) = bundle_path.parent() else {
        return Err(err(
            "ADP-IO",
            format!(
                "server bundle path has no parent: {}",
                bundle_path.display()
            ),
        ));
    };
    let Some(server_dir) = ssr_dir.parent() else {
        return Err(err(
            "ADP-IO",
            format!(
                "server bundle path has no grandparent: {}",
                bundle_path.display()
            ),
        ));
    };

    let dst_root = out_dir.join("server");
    std::fs::create_dir_all(&dst_root).map_err(|e| {
        err(
            "ADP-IO",
            format!("cannot create {}: {e}", dst_root.display()),
        )
    })?;

    let mut written = Vec::new();
    copy_dir_recursive(server_dir, &dst_root, &mut written)?;
    Ok(written)
}

/// Recursively copy a directory tree, accumulating the destination paths.
fn copy_dir_recursive(src: &Path, dst: &Path, written: &mut Vec<PathBuf>) -> Result<()> {
    let entries = std::fs::read_dir(src)
        .map_err(|e| err("ADP-IO", format!("cannot read {}: {e}", src.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| err("ADP-IO", format!("read_dir entry: {e}")))?;
        let file_type = entry.file_type().map_err(|e| {
            err(
                "ADP-IO",
                format!("file_type for {}: {e}", entry.path().display()),
            )
        })?;
        let child_src = entry.path();
        let rel = child_src
            .strip_prefix(src)
            .map_err(|e| err("ADP-IO", format!("relativize {}: {e}", child_src.display())))?;
        let child_dst = dst.join(rel);
        if file_type.is_dir() {
            std::fs::create_dir_all(&child_dst)
                .map_err(|e| err("ADP-IO", format!("mkdir {}: {e}", child_dst.display())))?;
            copy_dir_recursive(&child_src, &child_dst, written)?;
        } else if file_type.is_file() {
            let bytes = std::fs::read(&child_src)
                .map_err(|e| err("ADP-IO", format!("read {}: {e}", child_src.display())))?;
            written.push(write_bytes(child_dst, &bytes)?);
        }
        // Symlinks and other types: skip. The bundler doesn't emit them.
    }
    Ok(())
}

/// Copy the CLI's client asset directory (`dist/client/` — JS/CSS chunks,
/// images, fonts, etc.) into `<deploy>/client/`. This is required for
/// Vercel deployments so the platform serves static assets directly from the
/// deployment bundle instead of falling back to the origin.
///
/// Returns an empty vec if the client directory doesn't exist (e.g. a
/// server-only build).
fn copy_client_assets(artifact: &BuildArtifact, out_dir: &Path) -> Result<Vec<PathBuf>> {
    let client_src = artifact.out_dir.join("client");
    if !client_src.is_dir() {
        return Ok(Vec::new());
    }
    let dst_root = out_dir.join("client");
    std::fs::create_dir_all(&dst_root).map_err(|e| {
        err(
            "ADP-IO",
            format!("cannot create {}: {e}", dst_root.display()),
        )
    })?;
    let mut written = Vec::new();
    copy_dir_recursive(&client_src, &dst_root, &mut written)?;
    Ok(written)
}

/// Deno / Bun thin wrapper (same handler contract, runtime-specific serve call).
fn runtime_server_ts(target: Target, build_id: &str) -> String {
    let name = target.as_str();
    match target {
        Target::Deno => format!(
            "// Oxide {name} entry (§18). build_id: {build_id}\n\
             import handler from \"./server/index.js\";\n\
             \n\
             Deno.serve({{ port: Number(Deno.env.get(\"PORT\") ?? 3000), fetch: handler }});\n"
        ),
        _ => format!(
            "// Oxide {name} entry (§18). build_id: {build_id}\n\
             import handler from \"./server/index.js\";\n\
             \n\
             Bun.serve({{ port: Number(process.env.PORT ?? 3000), fetch: handler }});\n"
        ),
    }
}

/// `_headers` emitter (static hosts).
///
/// Each rule is one section: the path pattern on its own line followed by two-space
/// indented `Header: value` lines (header order = `BTreeMap` order, deterministic);
/// sections are separated by a blank line.
#[must_use]
pub fn emit_headers(rules: &[(String, BTreeMap<String, String>)]) -> String {
    let mut sections: Vec<String> = Vec::new();
    for (path, headers) in rules {
        let mut section = format!("{path}\n");
        for (name, value) in headers {
            // `write!` (not `format!` + `push_str`): the section buffer is
            // appended in place, no intermediate String per line.
            let _ = writeln!(section, "  {name}: {value}");
        }
        sections.push(section);
    }
    sections.join("\n")
}

/// `_redirects` emitter (static hosts): one `/from /to STATUS` line per rule;
/// status `0` means "platform default" and is emitted as `301`.
#[must_use]
pub fn emit_redirects(rules: &[(String, String, u16)]) -> String {
    let mut out = String::new();
    for (from, to, status) in rules {
        let status = if *status == 0 { 301 } else { *status };
        let _ = writeln!(out, "{from} {to} {status}");
    }
    out
}

/// Dockerfile for the `docker` target: distroless around `binary`, healthcheck,
/// non-root, reproducible layers (§18).
///
/// `embed = true` bakes the client asset dist into the image (`ARG` + `COPY`),
/// mirroring `adapter: 'binary', embed: true` (§18). The healthcheck invokes the
/// server binary's `health` subcommand — distroless images ship no shell/curl.
#[must_use]
pub fn dockerfile(embed: bool) -> String {
    let embed_block = if embed {
        "\n# Assets baked into the image (embed: true, §18).\nARG OXIDE_EMBED=1\nCOPY --from=build /src/dist /app/dist\nENV OXIDE_EMBEDDED_ASSETS=/app/dist\n"
    } else {
        ""
    };
    format!(
        "# syntax=docker/dockerfile:1\n\
         # Oxide docker target (§18) — distroless, non-root, healthcheck,\n\
         # reproducible layers. Generated by oxide-fw-adapters; do not edit.\n\n\
         FROM rust:1 AS build\n\
         WORKDIR /src\n\
         COPY . .\n\
         RUN cargo build --release -p oxide-fw-server\n\
         RUN strip target/release/server 2>/dev/null || true\n\n\
         FROM gcr.io/distroless/cc-debian12\n\
         WORKDIR /app\n\
         COPY --from=build /src/target/release/server /app/server\n\
         {embed_block}\
         USER nonroot:nonroot\n\
         ENV PORT=3000\n\
         EXPOSE 3000\n\
         HEALTHCHECK --interval=30s --timeout=3s --start-period=5s CMD [\"/app/server\", \"health\"]\n\
         ENTRYPOINT [\"/app/server\"]\n"
    )
}

/// Cloudflare Workers entry: WinterCG-compatible JS consuming the edge build (D18).
/// Deterministic; interpolates the `build_id` into a provenance comment.
#[must_use]
pub fn cloudflare_worker_entry(build_id: &str) -> String {
    // V2-E09 spec-shaped entry (docs/spec-v0.2-draft.md §V2-E09): the Worker
    // imports the wasm-bindgen glue (`edge.js` — `init`/`matchRoute`/`applyRules`)
    // and the JS-fallback handler (`handler.js`). When the `EDGE` wasm module
    // binding is present (`[wasm_modules]` in wrangler.toml) the Worker
    // instantiates it once and dispatches through the Rust matcher + rules
    // engine; when it is absent the JS-only handler dispatches. No silent JS
    // fallback for a shipped payload: an init failure is logged, not swallowed.
    let tpl = r#"// Oxide Cloudflare Workers entry (§18, §2 D18, §V2-E09). build_id: __BUILD_ID__
// WinterCG-compatible: the web-standard handler contract
// `(req: Request, env, ctx) => Promise<Response>`.
import { init, matchRoute, applyRules } from "./edge.js";
import handler from "./handler.js";

let ready = null;

// Best-effort KV tag index (§V2-E09): one KV key per tag listing the L0 keys
// that carry it. Capped at 4096 entries per tag and 16 tags per response — the
// index is eventually consistent (KV list lags), documented as best effort.
const TAG_INDEX_CAP = 4096;
const TAG_INDEX_MAX_TAGS = 16;
async function indexTags(env, l0Key, tagsHeader) {
  if (!env.OXIDE_KV || !tagsHeader) return;
  const tags = tagsHeader.split(",").map((t) => t.trim()).filter(Boolean);
  for (const tag of tags.slice(0, TAG_INDEX_MAX_TAGS)) {
    const idxKey = "tag:" + tag;
    const list = await env.OXIDE_KV.get(idxKey, "json").catch(() => null);
    const next = Array.isArray(list) ? list : [];
    if (!next.includes(l0Key)) next.push(l0Key);
    if (next.length > TAG_INDEX_CAP) next.shift();
    await env.OXIDE_KV.put(idxKey, JSON.stringify(next), { expirationTtl: 3600 });
  }
}

export default {
  async fetch(req, env, ctx) {
    const url = new URL(req.url);
    // Shipped payload: instantiate the wasm once (no silent JS fallback).
    if (env.EDGE) {
      try {
        ready ??= init(env.EDGE);
        await ready;
      } catch (e) {
        console.error("[oxide edge] wasm init failed for a shipped payload:", e);
        ready = null;
      }
    }
    if (env.EDGE && ready) {
      // §12.1: native rules (redirects/rewrites/headers) in Rust before any JS.
      const rule = applyRules(url.pathname, req.headers.get("accept-language") ?? "");
      if (rule && rule.redirect) {
        return Response.redirect(new URL(rule.redirect, url), rule.status || 308);
      }
      // Asset passthrough: Cloudflare ASSETS binding serves static assets
      // directly (also bypassed via _routes.json at the CDN).
      if (env.ASSETS) {
        const asset = await env.ASSETS.fetch(req);
        if (asset.status !== 404) return asset;
      }
      const m = matchRoute(url.pathname);
      if (!m) return new Response("Not Found", { status: 404 });
      // KV L0 get/put with TTL (§V2-E09): `l0:<route id>:<search>`.
      if (env.OXIDE_KV) {
        const key = "l0:" + m.id + ":" + url.search;
        const hit = await env.OXIDE_KV.get(key, "arrayBuffer");
        if (hit) {
          return new Response(hit, {
            headers: { "content-type": "text/html; charset=utf-8", "x-oxide-cache": "HIT" },
          });
        }
        const res = await handler(req, env, ctx);
        if (res.ok) {
          const body = await res.clone().arrayBuffer();
          ctx.waitUntil(env.OXIDE_KV.put(key, body, { expirationTtl: 60 }));
          ctx.waitUntil(indexTags(env, key, res.headers.get("x-oxide-tags")));
        }
        return res;
      }
    }
    // No wasm shipped (or init failed): the JS-only handler dispatches.
    return handler(req, env, ctx) ?? new Response("Not Found", { status: 404 });
  },
};
"#;
    tpl.replace("__BUILD_ID__", build_id)
}

/// The pure-JS fallback edge handler template (`edge.js` for the Cloudflare
/// target, §18 §2 D18): the raw text [`edge_handler_js`] stamps the build id
/// into. A module `const` (not an inline literal) keeps the function body to
/// the stamping it actually does — and keeps the 169-line template out of
/// the function's lint budget.
///
/// `WinterCG`-compatible ESM: exports `default(req, env, ctx) => Response`.
/// Loads `./edge.wasm` when present; that module provides the accelerated
/// `edge_cache_key`, `merge_head` and `encode_odf` functions compiled from
/// `oxide-fw-core-wasm`. When the wasm module is absent, the pure-JS fallbacks
/// below produce identical output, so the Worker is correct either way.
///
/// Edge cache keys are canonical blake3 L0 keys (`blake3("L0" NUL route
/// NUL params NUL vary NUL build_id)`, 64 hex chars), matching the native
/// `oxide-fw-cache` L0 key and the `oxide-fw-core-wasm` export. The JS fallback
/// carries a small BLAKE3 implementation so an edge deploy without the wasm
/// module still produces the same key.
const EDGE_FALLBACK_JS: &str = r#"// Oxide edge handler (spec §18, §2 D18). build_id: __BUILD_ID__
// WinterCG-compatible: default export is (req, env, ctx) => Promise<Response>.
// Loads ./edge.wasm when present; pure-JS fallbacks below are semantically
// identical to the WASM path (spec D18).

let wasm = null;
try {
  // V2-E09 / P0-1c: import the wasm-bindgen glue (`edge.js`) — the wasm's
  // `__wbindgen_*` imports need it. The Worker calls `init(env.EDGE)` before
  // dispatch (see `cloudflare_worker_entry`), so the glue's named exports
  // (`edge_cache_key`, `encode_odf`, …) are live by the time `useWasm` runs;
  // before init they throw and `useWasm` falls back to the JS implementation
  // below. No silent fallback for a SHIPPED payload: the Worker logs an
  // init failure; this catch only fires when the glue itself is absent.
  const mod = await import("./edge.js");
  wasm = mod;
} catch {
  // No glue shipped: JS fallbacks cover the same functions.
  wasm = null;
}

// ---- WASM preference --------------------------------------------------------
// B-02: prefer the accelerated export when `edge.wasm` loaded, and fall back
// to the JS implementation on absence OR any runtime error.
const useWasm = (fn, ...args) => {
  if (!wasm || typeof wasm[fn] !== "function") return null;
  try { return wasm[fn](...args); } catch { return null; }
};

// ---- BLAKE3 (fallback only) -------------------------------------------------
// Tiny single-key BLAKE3 for the no-wasm path. It replaces the old raw
// composite fallback so edge keys are byte-identical to native L0 keys.
const B3_IV = new Uint32Array([0x6A09E667,0xBB67AE85,0x3C6EF372,0xA54FF53A,0x510E527F,0x9B05688C,0x1F83D9AB,0x5BE0CD19]);
const B3_PERM = [2,6,3,10,7,0,4,13,1,11,12,5,9,14,15,8];
const b3u = (x) => x >>> 0;
const b3rot = (x, n) => b3u((x >>> n) | (x << (32 - n)));
function b3g(s, a, b, c, d, x, y) {
  s[a] = b3u(s[a] + s[b] + x); s[d] = b3rot(s[d] ^ s[a], 16);
  s[c] = b3u(s[c] + s[d]); s[b] = b3rot(s[b] ^ s[c], 12);
  s[a] = b3u(s[a] + s[b] + y); s[d] = b3rot(s[d] ^ s[a], 8);
  s[c] = b3u(s[c] + s[d]); s[b] = b3rot(s[b] ^ s[c], 7);
}
function b3compress(cv, block, counter, blockLen, flags) {
  const s = new Uint32Array(16);
  s.set(cv, 0); s[8] = B3_IV[0]; s[9] = B3_IV[1]; s[10] = B3_IV[2]; s[11] = B3_IV[3];
  s[12] = b3u(counter); s[13] = b3u(Math.floor(counter / 4294967296)); s[14] = blockLen; s[15] = flags;
  let m = block.slice();
  for (let r = 0; r < 7; r++) {
    b3g(s, 0, 4, 8, 12, m[0], m[1]); b3g(s, 1, 5, 9, 13, m[2], m[3]);
    b3g(s, 2, 6, 10, 14, m[4], m[5]); b3g(s, 3, 7, 11, 15, m[6], m[7]);
    b3g(s, 0, 5, 10, 15, m[8], m[9]); b3g(s, 1, 6, 11, 12, m[10], m[11]);
    b3g(s, 2, 7, 8, 13, m[12], m[13]); b3g(s, 3, 4, 9, 14, m[14], m[15]);
    if (r < 6) { const n = new Uint32Array(16); for (let i = 0; i < 16; i++) n[i] = m[B3_PERM[i]]; m = n; }
  }
  const out = new Uint32Array(16);
  for (let i = 0; i < 16; i++) out[i] = s[i] ^ s[i + 8];
  for (let i = 0; i < 8; i++) out[i + 8] = s[i + 8] ^ cv[i];
  return out;
}
function b3words(bytes) {
  const n = Math.max(1, Math.ceil(bytes.length / 64)) * 16;
  const w = new Uint32Array(n);
  for (let i = 0; i < bytes.length; i++) w[i >> 2] |= bytes[i] << ((i & 3) * 8);
  return w;
}
function b3chunk(chunk, counter) {
  const blocks = Math.max(1, Math.ceil(chunk.length / 64));
  const w = b3words(chunk);
  let cv = B3_IV.slice();
  let out = null;
  for (let i = 0; i < blocks; i++) {
    const len = i < blocks - 1 ? 64 : chunk.length - i * 64;
    const flags = (i === 0 ? 1 : 0) | (i === blocks - 1 ? 2 : 0);
    out = b3compress(cv, w.slice(i * 16, (i + 1) * 16), counter, len, flags);
    if (i < blocks - 1) cv = out.slice(0, 8);
  }
  return { cv: out.slice(0, 8), blocks, w, lastLen: chunk.length - (blocks - 1) * 64, counter };
}
function b3hex(bytes32) {
  let h = "";
  for (let i = 0; i < bytes32.length; i++) h += bytes32[i].toString(16).padStart(2, "0");
  return h;
}
function b3root(out) {
  const b = new Uint8Array(32);
  const dv = new DataView(b.buffer);
  for (let i = 0; i < 8; i++) dv.setUint32(i * 4, out[i], true);
  return b;
}
function blake3Hex(input) {
  const bytes = typeof input === "string" ? new TextEncoder().encode(input) : input;
  const chunks = [];
  for (let off = 0; off < bytes.length; off += 1024) chunks.push(bytes.subarray(off, Math.min(off + 1024, bytes.length)));
  if (chunks.length === 0) chunks.push(new Uint8Array(0));
  const leaves = chunks.map((c, i) => b3chunk(c, i));
  if (leaves.length === 1) {
    const l = leaves[0];
    let cv = B3_IV.slice();
    if (l.blocks > 1) {
      for (let i = 0; i < l.blocks - 1; i++) {
        const flags = i === 0 ? 1 : 0;
        cv = b3compress(cv, l.w.slice(i * 16, (i + 1) * 16), l.counter, 64, flags).slice(0, 8);
      }
    }
    const block = l.w.slice((l.blocks - 1) * 16, l.blocks * 16);
    return b3hex(b3root(b3compress(cv, block, l.counter, l.lastLen, (l.blocks === 1 ? 1 : 0) | 2 | 8)));
  }
  let level = leaves.map((l) => l.cv);
  while (level.length > 1) {
    const next = [];
    for (let i = 0; i < level.length; i += 2) {
      if (i + 1 >= level.length) { next.push(level[i]); continue; }
      const block = new Uint32Array(16);
      block.set(level[i], 0); block.set(level[i + 1], 8);
      const isRoot = level.length === 2;
      const out = b3compress(B3_IV, block, 0, 64, 4 | (isRoot ? 8 : 0));
      if (isRoot) return b3hex(b3root(out));
      next.push(out.slice(0, 8));
    }
    level = next;
  }
  return "";
}

// ---- edge cache key ---------------------------------------------------------
// Canonical L0 key: blake3 over layer, route, params, vary and build id,
// NUL-separated — the same bytes as `oxide_fw_cache::CacheKey::canonical_parts`.
function cacheKey(route, params, vary, build_id) {
  const viaWasm = useWasm("edge_cache_key", route, params, vary, build_id);
  if (viaWasm !== null) return String(viaWasm);
  return blake3Hex(["L0", route, params, vary, build_id].join("\u0000"));
}

// ---- head merge -------------------------------------------------------------
// Merge two head-tag models: layout (parent) then page (child). Dedupe by
// (kind, key) with page winning.
//
// NOTE (P0-1): NOT routed through wasm. The Rust `merge_head` merges flat
// `Vec<(String, String)>` pairs (one key per entry); the edge head model is
// structured (`{title, meta: [[k,v], ...], links, json_ld}`) with per-kind
// dedup. They are different algorithms, not two encodings of one. The old
// path silently returned [] (serde_json::from_str on an object into
// Vec<(String,String)> fails, unwrap_or_default discards the error, the
// parse of "[]" yields [] with no throw so the JS fallback never ran).
// A Rust port now exists — `merge_head_structured` in oxide-fw-core-wasm, a
// separate function with its own tests (not a reuse of the flat
// `merge_head`). Prefer it when the wasm module is loaded; fall back to the
// JS below, which is semantically identical.
function mergeHead(a, b) {
  const viaWasm = useWasm(
    "merge_head_structured",
    JSON.stringify(a ?? {}),
    JSON.stringify(b ?? {}),
  );
  if (viaWasm !== null) {
    try {
      return JSON.parse(String(viaWasm));
    } catch {
      // A malformed wasm reply falls through to the JS implementation.
    }
  }
  const out = { title: null, meta: [], links: [], json_ld: [] };
  for (const src of [a, b]) {
    if (!src) continue;
    if (src.title) out.title = src.title;
    if (src.meta) out.meta.push(...src.meta);
    if (src.links) out.links.push(...src.links);
    if (src.json_ld) out.json_ld.push(...src.json_ld);
  }
  out.meta = dedupe(out.meta, (t) => t[0]);
  out.links = dedupe(out.links, (t) => t[0] + ":" + JSON.stringify(t[1]));
  return out;
}
function dedupe(arr, keyFn) {
  const seen = new Map();
  for (const t of arr) seen.set(keyFn(t), t);
  return Array.from(seen.values());
}

// ---- ODF encoder ------------------------------------------------------------
// Minimal devalue-compatible JSON subset: primitives, arrays, objects. Maps,
// Sets, BigInt, Date and cyclic refs are server-side only; the client router
// uses the ~1 KB decoder in packages/oxide.
function encodeOdf(value) {
  const viaWasm = useWasm("encode_odf", JSON.stringify(value));
  if (viaWasm !== null) return viaWasm;
  const bytes = new TextEncoder().encode(JSON.stringify(value));
  return bytes;
}

// ---- request handling -------------------------------------------------------
async function handler(request, env, ctx) {
  const url = new URL(request.url);
  // Health endpoint (§12.2) — Rust answers in the binary target; here it is
  // trivial enough to answer from the Worker directly.
  if (request.method === "GET" && url.pathname === "/_oxide/health") {
    return new Response("ok", {
      status: 200,
      headers: { "content-type": "text/plain; charset=utf-8" },
    });
  }
  // Route dispatch: this default Worker handles everything not excluded by
  // `_routes.json` (assets bypass it at the CDN). The user's edge bundle
  // (`edge_bundle.js`) is dropped in by the CLI at build time when present.
  try {
    const user = await import("./edge_bundle.js");
    const r = await user.default(request, env, ctx);
    if (r) return r;
  } catch (e) {
    if (!/Cannot find module|Module not found/.test(String(e))) {
      return new Response("edge handler error: " + (e?.message ?? e), {
        status: 500,
        headers: { "content-type": "text/plain; charset=utf-8" },
      });
    }
    // No user bundle — fall through to 404.
  }
  return new Response("Not Found", { status: 404 });
}

export default { fetch: handler };
export { cacheKey, mergeHead, encodeOdf };
"#;

/// `edge.js` for the Cloudflare target (§18, §2 D18): the stamped
/// [`EDGE_FALLBACK_JS`] template — semantically identical with or without
/// the optional wasm accelerator.
#[must_use]
pub fn edge_handler_js(build_id: &str) -> String {
    EDGE_FALLBACK_JS.replace("__BUILD_ID__", build_id)
}

/// `vercel.json` variant that uses the newer `functions` layout (§18).
///
/// Instead of a rewrite that fans every path to `/api/handler`, this
/// registers the `api/handler` function with an explicit memory /
/// `maxDuration` budget and lets Vercel route at the edge. Deploy with
/// `vercel deploy --prebuilt`. Same handler file, same relative import
/// — only the routing config differs.
#[must_use]
pub fn vercel_functions_json(build_id: &str) -> serde_json::Value {
    serde_json::json!({
        "version": 2,
        "name": format!("oxide-{build_id}"),
        "functions": {
            "api/handler.mjs": {
                "runtime": "nodejs20.x",
                "memory": 1024,
                "maxDuration": 30
            }
        },
        "rewrites": [
            { "source": "/(.*)", "destination": "/api/handler" }
        ]
    })
}

/// `deno.json` for the Deno Deploy target (§18). Declares the deploy
/// entrypoint so `deployctl deploy` / Git-linked projects pick up the
/// server bundle without a manual `--entrypoint` flag.
#[must_use]
pub fn deno_deploy_config(build_id: &str) -> String {
    format!(
        "{{\n  \"name\": \"oxide-{build_id}\",\n  \"version\": \"0.1.0\",\n  \
         \"deploy\": {{\n    \"entrypoint\": \"server.ts\"\n  }}\n}}\n"
    )
}

/// `wrangler.toml` for the Cloudflare **Pages** target. Uses the Pages
/// convention (`pages_build_output_dir`) instead of `main =`, so
/// `wrangler pages deploy <dir>` and Git-integrated Pages projects both
/// pick up the emitted `_worker.js` automatically.
#[must_use]
pub fn cloudflare_pages_wrangler_toml(build_id: &str, has_wasm: bool) -> String {
    let mut s = String::new();
    s.push_str("# Oxide Cloudflare Pages target (§18). Generated by oxide-fw-adapters.\n");
    let _ = writeln!(s, "name = \"oxide-{build_id}\"");
    s.push_str("pages_build_output_dir = \".\"\n");
    s.push_str("compatibility_date = \"2024-09-23\"\n");
    s.push_str("compatibility_flags = [\"nodejs_compat\"]\n");
    if has_wasm {
        s.push_str("\n[wasm_modules]\n");
        s.push_str("edge = \"./edge.wasm\"\n");
    }
    s.push_str("\n# Static assets in this directory are served by the Pages CDN\n");
    s.push_str("# and bypass the Worker via _routes.json.\n");
    s
}

/// `wrangler.toml` for the Cloudflare target. Declares the wasm module
/// binding when `edge.wasm` is present.
#[must_use]
pub fn cloudflare_wrangler_toml(build_id: &str, has_wasm: bool) -> String {
    let mut s = String::new();
    s.push_str("# Oxide Cloudflare Workers target (§18). Generated by oxide-fw-adapters.\n");
    let _ = writeln!(s, "name = \"oxide-{build_id}\"");
    s.push_str("main = \"worker.js\"\n");
    s.push_str("compatibility_date = \"2024-09-23\"\n");
    s.push_str("compatibility_flags = [\"nodejs_compat\"]\n");
    if has_wasm {
        s.push_str("\n[wasm_modules]\n");
        s.push_str("edge = \"./edge.wasm\"\n");
    }
    s.push_str("\n# Static assets bypass the Worker via _routes.json and are served\n");
    s.push_str("# directly by the Cloudflare CDN. Upload ./assets/ to your bucket.\n");
    s
}

/// Node server entry for the `node` target (uses the `NodeHost` backend, §18).
///
/// Dependency-free bridge: imports the server bundle export (`./server/index.js`,
/// which must export the web-standard handler) and serves it over `node:http`,
/// converting Node req/res to `Request`/`Response`.
#[must_use]
pub fn node_server_entry(build_id: &str) -> String {
    // Raw string + replace (not `\`-continuation): a trailing `\` strips the
    // next line's leading whitespace, which silently un-indents the emitted
    // JS. The snapshot suite caught this — keep the emitted body indented.
    let tpl = r#"// Oxide node target entry (§18). build_id: __BUILD_ID__
// Bridges Node's http server to the web-standard handler contract
// `(Request) => Promise<Response>` exported by the server bundle.
import http from "node:http";
import handler from "./server/index.js";

const port = Number(process.env.PORT ?? 3000);

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url ?? "/", `http://${req.headers.host ?? "localhost"}`);
  const headers = new Headers();
  for (let i = 0; i < req.rawHeaders.length; i += 2) {
    headers.append(req.rawHeaders[i], req.rawHeaders[i + 1]);
  }
  const method = req.method ?? "GET";
  const hasBody = method !== "GET" && method !== "HEAD";
  const request = new Request(url, {
    method,
    headers,
    body: hasBody ? req : undefined,
    ...(hasBody ? { duplex: "half" } : {}),
  });
  const response = await handler(request);
  res.statusCode = response.status;
  response.headers.forEach((value, key) => res.setHeader(key, value));
  if (response.body) {
    for await (const chunk of response.body) res.write(chunk);
  }
  res.end();
});

server.listen(port);
"#;
    tpl.replace("__BUILD_ID__", build_id)
}

#[cfg(test)]
mod tests;
