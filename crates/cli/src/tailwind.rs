// Section 6.6 / D5: native Tailwind v4 integration.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use oxide_fw_assets::{CssBackend as _, CssInput, CssKind, LightningCssBackend};
use oxide_fw_config::OxideConfig;
use oxide_fw_diagnostics::{Diagnostic, OxideError};
use oxide_fw_jshost::{Pool, ToolingModules};

pub struct TailwindOutput {
    pub entry: PathBuf,
    pub css: String,
}

fn bld_err(msg: impl Into<String>) -> OxideError {
    OxideError(Box::new(Diagnostic::error("BLD-TAILWIND", msg)))
}

/// True when the config declares the @oxide-fw/tailwind plugin.
///
/// The static config extractor parses `plugins: [tailwind()]` into
/// `{ name: "tailwind" }` — same convention as `framework: react()` becoming
/// `{ name: "react" }`. The runtime object produced by `tailwind()` is
/// `{ name: "@oxide-fw/tailwind", engine: "tailwind" }`. Match all three forms.
pub fn has_tailwind(cfg: &OxideConfig) -> bool {
    cfg.plugins.iter().any(|p| {
        p.get("engine").and_then(|e| e.as_str()) == Some("tailwind")
            || p.get("name").and_then(|n| n.as_str()) == Some("@oxide-fw/tailwind")
            || p.get("name").and_then(|n| n.as_str()) == Some("tailwind")
    })
}

/// True for source files that could contain tailwind class names.
/// Excludes .server.ts/.server.tsx (server-only, no client classes),
/// oxide.config.* (the config file itself), and .css/.scss/.sass
/// (those go through HmrBehavior::StyleSwap).
pub fn is_tailwind_relevant(path: &str) -> bool {
    is_source_file(path)
        || (path.contains("/src/styles/") && path.to_ascii_lowercase().ends_with(".css"))
}

pub fn is_source_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".server.ts") || lower.ends_with(".server.tsx") {
        return false;
    }
    if lower.contains("oxide.config") {
        return false;
    }
    if lower.ends_with(".css") || lower.ends_with(".scss") || lower.ends_with(".sass") {
        return false;
    }
    [".ts", ".tsx", ".js", ".jsx", ".vue", ".svelte", ".html"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Glob pattern for source files the Tailwind scanner walks, in the
/// project's own `src/` and in every linked package's `src/`.
const TAILWIND_SOURCE_PATTERN: &str = "**/*.{ts,tsx,js,jsx,vue,svelte,html,md,mdx}";

/// One `{ base, pattern, negated }` source entry for the Tailwind scanner
/// (`Scanner.scan()` walks `base` with `pattern`).
fn scan_source(base: &Path) -> serde_json::Value {
    serde_json::json!({
        "base": base.to_string_lossy(),
        "pattern": TAILWIND_SOURCE_PATTERN,
        "negated": false
    })
}

/// The Tailwind scan sources for a project: its own `src/` first, then the
/// `src/` of every workspace-linked package it (transitively) depends on.
///
/// A project that renders a linked package's components — a shared UI
/// library, the framework packages — needs that package's classes in its
/// CSS. The scan used to cover only the project's own `src/`, so classes
/// used exclusively by linked packages (a grid crossfade's `col-start-1` /
/// `row-start-1`, `sr-only`, `inset-0`, …) were never generated and the
/// components lost their layout. No package name is hardcoded: linked
/// packages are resolved from the dependency specs (see
/// `linked_package_dirs`).
#[must_use]
pub fn tailwind_scan_sources(root: &Path) -> Vec<serde_json::Value> {
    let mut sources = vec![scan_source(&root.join("src"))];
    for dir in linked_package_dirs(root) {
        let src = dir.join("src");
        if src.is_dir() {
            sources.push(scan_source(&src));
        }
    }
    sources
}

/// Dependency sections of a `package.json` that can carry linked packages.
const DEP_SECTIONS: &[&str] = &[
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
];

/// Read a `package.json` as JSON; `None` when unreadable or malformed.
/// A broken manifest is never fatal for CSS: the package is skipped.
fn read_manifest(dir: &Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(dir.join("package.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

/// `(name, spec)` pairs declared in every dependency section of `dir`'s
/// manifest. Malformed entries are skipped.
fn dependency_specs(dir: &Path) -> Vec<(String, String)> {
    let Some(manifest) = read_manifest(dir) else {
        return Vec::new();
    };
    let Some(obj) = manifest.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for section in DEP_SECTIONS {
        let Some(deps) = obj.get(*section).and_then(|v| v.as_object()) else {
            continue;
        };
        for (name, spec) in deps {
            if let Some(spec) = spec.as_str() {
                out.push((name.clone(), spec.to_string()));
            }
        }
    }
    out
}

/// The directories of the workspace-linked packages `root` (transitively)
/// depends on, canonicalized and deduplicated. The project root itself is
/// never included.
///
/// Resolution is by dependency spec (see `resolve_linked_dep`): `link:`
/// paths resolve against the declaring package, `workspace:` specs
/// resolve through the manager-materialized `node_modules` link or the
/// workspace member list, and any other spec is kept only when its
/// `node_modules` entry resolves to a source checkout outside every
/// `node_modules` tree — which is how a manager-materialized link (e.g. a
/// pnpm `overrides: link:`) shows up on disk.
///
/// Unresolvable or unreadable entries are skipped silently: a missing
/// link is the package manager's business, not the CSS build's.
#[must_use]
pub fn linked_package_dirs(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    if let Ok(canon) = std::fs::canonicalize(root) {
        visited.insert(canon);
    }
    let mut queue: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = queue.pop() {
        for (name, spec) in dependency_specs(&dir) {
            let Some(pkg_dir) = resolve_linked_dep(&dir, &name, &spec) else {
                continue;
            };
            let Ok(canon) = std::fs::canonicalize(&pkg_dir) else {
                continue;
            };
            if !visited.insert(canon.clone()) {
                continue;
            }
            out.push(canon.clone());
            queue.push(canon);
        }
    }
    out
}

/// Resolve one dependency of `from_dir` to its on-disk package directory,
/// when the dependency is a workspace link (see `linked_package_dirs`).
/// Returns `None` for registry installs and unresolvable entries.
fn resolve_linked_dep(from_dir: &Path, name: &str, spec: &str) -> Option<PathBuf> {
    if let Some(target) = spec.strip_prefix("link:") {
        return std::fs::canonicalize(from_dir.join(target)).ok();
    }
    if spec.starts_with("workspace:") {
        if let Some(p) = resolve_node_modules_link(from_dir, name) {
            return Some(p);
        }
        return find_workspace_member(from_dir, name);
    }
    resolve_node_modules_link(from_dir, name).filter(|p| !is_inside_node_modules(p))
}

/// Resolve `from_dir/node_modules/<name>` through symlinks — what pnpm,
/// npm and yarn materialize for a linked dependency. `None` when the entry
/// does not exist or cannot be resolved.
fn resolve_node_modules_link(from_dir: &Path, name: &str) -> Option<PathBuf> {
    std::fs::canonicalize(from_dir.join("node_modules").join(name)).ok()
}

/// True when `path` has a `node_modules` component — i.e. it is an
/// installed registry package (typically under `node_modules/.pnpm/...`),
/// not a source checkout a link points at.
fn is_inside_node_modules(path: &Path) -> bool {
    path.components().any(
        |c| matches!(c, std::path::Component::Normal(s) if s.to_string_lossy() == "node_modules"),
    )
}

/// Walk up from `dir` to the workspace root: the nearest ancestor holding
/// a `pnpm-workspace.yaml`, or a `package.json` with a `workspaces` field.
/// `None` when the project is not in a workspace.
fn find_workspace_root(dir: &Path) -> Option<PathBuf> {
    let mut cur: Option<&Path> = Some(dir);
    while let Some(d) = cur {
        if d.join("pnpm-workspace.yaml").is_file() {
            return Some(d.to_path_buf());
        }
        if read_manifest(d).is_some_and(|m| m.get("workspaces").is_some()) {
            return Some(d.to_path_buf());
        }
        cur = d.parent();
    }
    None
}

/// The workspace member directory whose `package.json` `name` is `name`,
/// found via the workspace root's member globs. Used for `workspace:`
/// specs when the manager has not materialized the `node_modules` link
/// (e.g. before the first install).
fn find_workspace_member(from_dir: &Path, name: &str) -> Option<PathBuf> {
    let ws_root = find_workspace_root(from_dir)?;
    for member in workspace_members(&ws_root) {
        let manifest_name = read_manifest(&member)
            .and_then(|m| m.get("name").and_then(|v| v.as_str()).map(str::to_string));
        if manifest_name.as_deref() == Some(name) {
            return std::fs::canonicalize(member).ok();
        }
    }
    None
}

/// Workspace member directories of `ws_root`, from its
/// `pnpm-workspace.yaml` `packages:` globs or its `package.json`
/// `workspaces` globs. Only directories holding a `package.json` are
/// returned.
fn workspace_members(ws_root: &Path) -> Vec<PathBuf> {
    let mut globs: Vec<String> = Vec::new();
    if let Some(packages) = read_pnpm_workspace_packages(ws_root) {
        globs.extend(packages);
    } else if let Some(manifest) = read_manifest(ws_root) {
        globs.extend(read_workspaces_globs(&manifest));
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for glob in globs {
        for dir in expand_workspace_glob(ws_root, &glob) {
            if dir.join("package.json").is_file() && !out.contains(&dir) {
                out.push(dir);
            }
        }
    }
    out
}

/// The `packages:` globs of a `pnpm-workspace.yaml`, parsed minimally:
/// the top-level `packages:` key followed by `- <glob>` items. `None`
/// when the file is absent or declares no `packages:` key. The file's
/// other keys (`overrides:`, `patchedDependencies:`, …) are ignored.
fn read_pnpm_workspace_packages(ws_root: &Path) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(ws_root.join("pnpm-workspace.yaml")).ok()?;
    let mut packages: Vec<String> = Vec::new();
    let mut in_packages = false;
    for line in text.lines() {
        if line.starts_with("packages:") {
            in_packages = true;
            continue;
        }
        if !in_packages {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            if let Some(glob) = line.trim().strip_prefix("- ") {
                let glob = glob.trim().trim_matches(|c| c == '"' || c == '\'');
                if !glob.is_empty() {
                    packages.push(glob.to_string());
                }
                continue;
            }
            if line.trim().is_empty() {
                continue;
            }
            // An indented non-item line ends the list.
            break;
        }
        // A non-indented line is the next top-level key: the list is over.
        break;
    }
    if packages.is_empty() {
        None
    } else {
        Some(packages)
    }
}

/// The `workspaces` globs of a `package.json` manifest: either a bare
/// array, or an object with a `packages` array (the npm/yarn shapes).
fn read_workspaces_globs(manifest: &serde_json::Value) -> Vec<String> {
    match manifest.get("workspaces") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Some(serde_json::Value::Object(map)) => map
            .get("packages")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Expand one workspace glob against `ws_root`, segment by segment. A
/// segment of `*` matches every subdirectory, `prefix*` / `*suffix`
/// match directory names by affix, anything else is literal. Recursive
/// `**` is not supported — workspace globs in practice are one level
/// (`packages/*`).
fn expand_workspace_glob(ws_root: &Path, glob: &str) -> Vec<PathBuf> {
    let mut dirs = vec![ws_root.to_path_buf()];
    for segment in glob.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        let mut next: Vec<PathBuf> = Vec::new();
        for dir in &dirs {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let matches = if segment == "*" {
                    true
                } else if let Some(prefix) = segment.strip_suffix('*') {
                    name.starts_with(prefix)
                } else if let Some(suffix) = segment.strip_prefix('*') {
                    name.ends_with(suffix)
                } else {
                    name == segment
                };
                if matches {
                    next.push(path);
                }
            }
        }
        dirs = next;
        if dirs.is_empty() {
            break;
        }
    }
    dirs
}

async fn compute_css(
    pool: Arc<dyn Pool>,
    cfg: &OxideConfig,
    root: &Path,
) -> Result<Option<(PathBuf, String)>, OxideError> {
    let entry = match find_entry_css(root) {
        Ok(Some(p)) => p,
        Ok(None) => {
            eprintln!(
                "oxide: tailwind plugin active but no stylesheet under src/styles/ contains `@import \"tailwindcss\"` — skipping Tailwind"
            );
            return Ok(None);
        }
        Err(e) => return Err(bld_err(format!("walk src/styles: {e}"))),
    };

    // [wr104] Pass source globs so Scanner.scan() walks src/ directly —
    // the project's own src/ plus the src/ of every workspace-linked
    // package it depends on (a shared UI library's classes must land in
    // the project's CSS too; see `tailwind_scan_sources`).
    let sources = tailwind_scan_sources(root);

    let tooling = ToolingModules::new(pool);
    let candidates = tooling.tailwind_scan(sources, Vec::new()).await?;
    let css_src = std::fs::read_to_string(&entry)
        .map_err(|e| bld_err(format!("read {}: {e}", entry.display())))?;
    let base = entry
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let tailwind_css = tooling.tailwind_build(&css_src, &base, &candidates).await?;
    if candidates.len() >= 8 && tailwind_css.trim().len() < 64 {
        return Err(bld_err(
            "BLD-TAILWIND-EMPTY: Tailwind compile produced empty/near-empty CSS. The entry stylesheet is likely corrupt.",
        ));
    }

    let input = CssInput {
        code: tailwind_css,
        file: Some(entry.to_string_lossy().to_string()),
        kind: CssKind::Global,
        minify: false,
        targets: vec![cfg.build.target.clone()],
    };
    let out = LightningCssBackend
        .transform(&input)
        .map_err(|e| bld_err(format!("lightningcss: {}", e.0.message)))?;

    Ok(Some((entry, out.code)))
}

/// [wr104] Fallback: if src/styles/*.css has `@import "tailwindcss"`,
/// Tailwind is active. Catches `plugins: [tailwind()]` when the static
/// config extractor fails on zero-arg factory calls.
fn css_has_tailwind_import(root: &Path) -> bool {
    // Walk src/styles recursively (future-proof) and src/styles itself.
    fn scan_dir(dir: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if scan_dir(&path) {
                    return true;
                }
                continue;
            }
            if !path.extension().map(|e| e == "css").unwrap_or(false) {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            if content.contains("@import \"tailwindcss\"")
                || content.contains("@import 'tailwindcss'")
            {
                return true;
            }
        }
        false
    }
    scan_dir(&root.join("src/styles"))
}

pub async fn precompute(
    pool: Arc<dyn Pool>,
    cfg: &OxideConfig,
    root: &Path,
) -> Result<Option<TailwindOutput>, OxideError> {
    if !has_tailwind(cfg) && !css_has_tailwind_import(root) {
        return Ok(None);
    }
    match compute_css(pool, cfg, root).await? {
        Some((entry, css)) => Ok(Some(TailwindOutput { entry, css })),
        None => Ok(None),
    }
}

/// Dev-time HMR: rebuild CSS and overwrite the existing dist/client/tailwind-*.css.
/// Returns (url, css) when the CSS changed, None when no-op.
pub async fn rebuild_for_dev(
    pool: Arc<dyn Pool>,
    cfg: &OxideConfig,
    root: &Path,
) -> Result<Option<(String, String)>, OxideError> {
    if !has_tailwind(cfg) {
        return Ok(None);
    }

    let dist = root.join("dist").join("client");
    let existing = std::fs::read_dir(&dist).ok().and_then(|rd| {
        rd.filter_map(Result::ok).map(|e| e.path()).find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("tailwind-") && n.ends_with(".css"))
                .unwrap_or(false)
        })
    });
    let Some(existing_path) = existing else {
        return Ok(None);
    };

    let Some((_entry, new_css)) = compute_css(pool, cfg, root).await? else {
        return Ok(None);
    };

    let current = std::fs::read_to_string(&existing_path).unwrap_or_default();
    if current == new_css {
        return Ok(None);
    }

    std::fs::write(&existing_path, &new_css)
        .map_err(|e| bld_err(format!("write {}: {e}", existing_path.display())))?;

    let basename = existing_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tailwind.css");
    Ok(Some((format!("/client/{basename}"), new_css)))
}

fn find_entry_css(root: &Path) -> std::io::Result<Option<PathBuf>> {
    let styles = root.join("src").join("styles");
    if !styles.is_dir() {
        return Ok(None);
    }
    for entry in std::fs::read_dir(&styles)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("css") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if text.contains("@import \"tailwindcss\"") || text.contains("@import 'tailwindcss'") {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Write a minimal `package.json` (`name` + `dependencies`) into `dir`.
    fn write_manifest(dir: &Path, name: &str, deps: &[(&str, &str)]) {
        let mut obj = serde_json::json!({ "name": name });
        let map = obj.as_object_mut().expect("json object");
        let mut deps_obj = serde_json::Map::new();
        for (n, s) in deps {
            deps_obj.insert(
                (*n).to_string(),
                serde_json::Value::String((*s).to_string()),
            );
        }
        map.insert(
            "dependencies".to_string(),
            serde_json::Value::Object(deps_obj),
        );
        std::fs::write(
            dir.join("package.json"),
            serde_json::to_string(&obj).unwrap(),
        )
        .unwrap();
    }

    /// Fixture workspace: `apps/site` depends on `@acme/ui` (`workspace:*`)
    /// and `@acme/other` (`link:../../packages/other`); `react` is a
    /// registry install (a real directory under `node_modules/.pnpm`).
    /// With `write_workspace_file`, the root also carries a
    /// `pnpm-workspace.yaml` listing `apps/*` and `packages/*`, so the
    /// `workspace:` dep resolves through the member list without any
    /// `node_modules` symlink.
    /// Returns `(tempdir, project, ui, other)`.
    fn linked_fixture(
        write_workspace_file: bool,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let project = ws.join("apps/site");
        let ui = ws.join("packages/ui");
        let other = ws.join("packages/other");
        for d in [&project, &ui, &other] {
            std::fs::create_dir_all(d.join("src")).unwrap();
        }
        if write_workspace_file {
            std::fs::write(
                ws.join("pnpm-workspace.yaml"),
                "packages:\n  - apps/*\n  - packages/*\n",
            )
            .unwrap();
        }
        write_manifest(
            &project,
            "site",
            &[
                ("@acme/ui", "workspace:*"),
                ("@acme/other", "link:../../packages/other"),
                ("react", "^19.0.0"),
            ],
        );
        write_manifest(&ui, "@acme/ui", &[]);
        write_manifest(&other, "@acme/other", &[]);
        // Registry install shape: a real directory under node_modules/.pnpm.
        let pnpm_store = project.join("node_modules/.pnpm/react@19.0.0/node_modules/react");
        std::fs::create_dir_all(&pnpm_store).unwrap();
        write_manifest(&pnpm_store, "react", &[]);
        (tmp, project, ui, other)
    }

    #[test]
    fn linked_package_dirs_resolves_link_and_workspace_specs() {
        let (_tmp, project, ui, other) = linked_fixture(true);
        let dirs = linked_package_dirs(&project);
        assert_eq!(dirs.len(), 2, "linked dirs: {dirs:?}");
        assert!(dirs.contains(&std::fs::canonicalize(&ui).unwrap()));
        assert!(dirs.contains(&std::fs::canonicalize(&other).unwrap()));
        // The registry install must NOT be treated as a linked package.
        assert!(!dirs.iter().any(|d| d.ends_with("react")));
    }

    #[test]
    fn linked_package_dirs_follows_transitive_links_and_ignores_cycles() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let project = ws.join("apps/site");
        let a = ws.join("packages/a");
        let b = ws.join("packages/b");
        for d in [&project, &a, &b] {
            std::fs::create_dir_all(d.join("src")).unwrap();
        }
        write_manifest(&project, "site", &[("@acme/a", "workspace:*")]);
        // a links b, b links back to a: the walk must terminate.
        write_manifest(&a, "@acme/a", &[("@acme/b", "workspace:*")]);
        write_manifest(&b, "@acme/b", &[("@acme/a", "workspace:*")]);
        std::fs::write(
            ws.join("pnpm-workspace.yaml"),
            "packages:\n  - apps/*\n  - packages/*\n",
        )
        .unwrap();
        let dirs = linked_package_dirs(&project);
        assert_eq!(dirs.len(), 2, "linked dirs: {dirs:?}");
        assert!(dirs.contains(&std::fs::canonicalize(&a).unwrap()));
        assert!(dirs.contains(&std::fs::canonicalize(&b).unwrap()));
    }

    #[test]
    #[cfg(unix)]
    fn linked_package_dirs_resolves_workspace_spec_through_node_modules_symlink() {
        let (_tmp, project, ui, _other) = linked_fixture(false);
        std::fs::create_dir_all(project.join("node_modules/@acme")).unwrap();
        std::os::unix::fs::symlink(&ui, project.join("node_modules/@acme/ui")).unwrap();
        let dirs = linked_package_dirs(&project);
        assert_eq!(dirs.len(), 2, "linked dirs: {dirs:?}");
        assert!(dirs.contains(&std::fs::canonicalize(&ui).unwrap()));
    }

    #[test]
    fn tailwind_scan_sources_include_linked_package_src() {
        let (_tmp, project, _ui, _other) = linked_fixture(true);
        let sources = tailwind_scan_sources(&project);
        let bases: Vec<String> = sources
            .iter()
            .filter_map(|s| s.get("base").and_then(|b| b.as_str()).map(str::to_string))
            .collect();
        assert_eq!(bases.len(), 3, "scan sources: {bases:?}");
        assert!(
            bases.first().is_some_and(|b| b.ends_with("apps/site/src")),
            "first scan source must be the project src: {bases:?}"
        );
        assert!(bases.iter().any(|b| b.ends_with("packages/ui/src")));
        assert!(bases.iter().any(|b| b.ends_with("packages/other/src")));
    }

    /// A class used only by a linked package's sources must reach the CSS
    /// `precompute` builds. The real Tailwind compiler runs in the JS
    /// tooling pool, so the test scripts that pool: the `scan` call must
    /// receive the linked package's `src/` as a source, and the `build`
    /// call returns canned CSS for the scanned candidates.
    #[tokio::test]
    async fn precompute_includes_linked_package_classes() {
        use oxide_fw_jshost::JsHost as _;
        let (_tmp, project, ui, _other) = linked_fixture(true);
        std::fs::create_dir_all(project.join("src/styles")).unwrap();
        std::fs::write(
            project.join("src/styles/app.css"),
            "@import \"tailwindcss\";\n",
        )
        .unwrap();
        std::fs::write(
            project.join("src/page.tsx"),
            "export default function Page() { return <main className=\"flex\">x</main>; }\n",
        )
        .unwrap();
        std::fs::write(
            ui.join("src/Widget.tsx"),
            "export function Widget() { return <span className=\"col-start-1 sr-only\">x</span>; }\n",
        )
        .unwrap();

        let seen_sources: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&seen_sources);
        let host = oxide_fw_jshost::ScriptedHost::with_handler(Arc::new(move |_entry, input| {
            let payload = input.payload;
            let export = payload.get("export").and_then(|v| v.as_str()).unwrap_or("");
            match export {
                "scan" => {
                    let sources = payload
                        .get("args")
                        .and_then(|a| a.as_array())
                        .and_then(|a| a.first())
                        .and_then(|v| v.get("sources"))
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    if let Ok(mut guard) = seen.lock() {
                        *guard = sources
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|s| {
                                        s.get("base").and_then(|b| b.as_str()).map(str::to_string)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                    }
                    let body =
                        serde_json::to_vec(&serde_json::json!(["flex", "col-start-1", "sr-only"]))
                            .unwrap();
                    Ok(oxide_fw_jshost::CallStream::Complete(bytes::Bytes::from(
                        body,
                    )))
                }
                "build" => {
                    let body = serde_json::to_vec(&serde_json::json!({
                        "css": ".flex{display:flex}.col-start-1{grid-column-start:1}.sr-only{position:absolute}",
                    }))
                    .unwrap();
                    Ok(oxide_fw_jshost::CallStream::Complete(bytes::Bytes::from(
                        body,
                    )))
                }
                other => Err(oxide_fw_jshost::err(
                    "JSH-TOOLING",
                    format!("unexpected tooling export {other}"),
                )),
            }
        }));
        let pool = host
            .tooling_pool(oxide_fw_jshost::PoolConfig::default())
            .unwrap();

        let out = precompute(pool, &oxide_fw_config::OxideConfig::default(), &project)
            .await
            .expect("precompute")
            .expect("tailwind output");
        assert!(
            out.css.contains(".col-start-1"),
            "linked package class missing from built CSS: {}",
            out.css
        );
        assert!(out.css.contains(".sr-only"), "sr-only missing: {}", out.css);
        let bases = seen_sources.lock().unwrap();
        assert!(
            bases.iter().any(|b| b.ends_with("packages/ui/src")),
            "scan sources must include the linked package src: {bases:?}"
        );
        assert!(
            bases.first().is_some_and(|b| b.ends_with("apps/site/src")),
            "first scan source must be the project src: {bases:?}"
        );
    }
}
