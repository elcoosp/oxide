//! Typed route generation (§8.3) and the deterministic `oxide routes` table (§19.1).
//!
//! Outputs (deterministic: sorted, stable text):
//! - `.oxide/types/routes.d.ts` — `OxideRoutes` union, `RouteParams` map, `href()`
//!   overloads, a `LoaderEvent`/`LoaderInput` map (params + parsed searchParams,
//!   §8.3), per-route `RouteData`, and a `declare module "oxide"` augmentation.
//! - `.oxide/types/routes.json` — machine-readable manifest (id, pattern, params,
//!   kind, render mode, tags, slot, hasServerModule).

use std::fs;
use std::path::{Path, PathBuf};

use crate::matcher::EntryLike;
use crate::segment::{SegKind, classify};
use crate::{Result, RouteEntry, RouteTree, ferr, kind_str};

/// URL pattern with encoded segments, e.g. `/blog/:slug`, `/docs/*rest`, `/files/:name{\.md}`.
pub(crate) fn pattern_encoded(segments: &[String]) -> String {
    if segments.is_empty() {
        return "/".to_string();
    }
    format!("/{}", segments.join("/"))
}

/// TS template-literal pattern: params become `${string}`, e.g. `` `/blog/${string}` ``.
fn pattern_ts(segments: &[String]) -> String {
    if segments.is_empty() {
        return "/".to_string();
    }
    let parts: Vec<&str> = segments
        .iter()
        .map(|s| match classify(s) {
            SegKind::Static(s) => s,
            _ => "${string}",
        })
        .collect();
    format!("/{}", parts.join("/"))
}

/// Param names in segment order (catch-alls keep their declared name).
fn param_names(segments: &[String]) -> Vec<String> {
    segments
        .iter()
        .filter_map(|s| match classify(s) {
            SegKind::Param { name, .. } => Some(name.to_string()),
            SegKind::CatchAll(n) | SegKind::OptionalCatchAll(n) => Some(n.to_string()),
            SegKind::Static(_) => None,
        })
        .collect()
}

/// Quote a pattern for the `.d.ts`: template literals when it interpolates.
fn ts_lit(pattern: &str) -> String {
    if pattern.contains("${string}") {
        format!("`{pattern}`")
    } else {
        format!("\"{pattern}\"")
    }
}

/// A map key for the given pattern: a quoted literal for static patterns,
/// a template-literal *index signature* for parameterised ones — a bare
/// template literal is not a valid property name in a type literal
/// (`TS1131`), which is what made the emitted `.d.ts` fail `tsc`.
fn ts_key(pattern: &str) -> String {
    if pattern.contains("${string}") {
        format!("[k: `{pattern}`]")
    } else {
        format!("\"{pattern}\"")
    }
}

/// One deduped route row for type emission: (ts pattern, encoded pattern,
/// param names, sibling `page.server.ts` path).
/// One typegen row: a URL-addressable entry and its resolved server
/// module, plus the V2-E02 search dimension the row declares.
struct RouteRow {
    /// TS template-literal pattern: params become `${string}`.
    ts: String,
    /// Param names in segment order.
    params: Vec<String>,
    /// The sibling `page.server.ts` path (routes-root joined).
    server: PathBuf,
    /// V2-E02: the server module declares `export const searchSchema` —
    /// a Standard Schema value typegen delegates inference for.
    search: bool,
    /// The per-route import name for the schema value
    /// (`s_` + the sanitized pattern), stable and unique per route.
    import: String,
    /// The extensionless import path from the types dir to the server
    /// module, as written in the emitted `.d.ts`.
    import_path: String,
}

/// The `s_` import name for a route: the encoded pattern with every
/// non-alphanumeric run collapsed to a single `_` (`/blog/[slug]` →
/// `blog_slug`; the root `/` → `index`).
fn import_name(encoded: &str) -> String {
    let mut out = String::with_capacity(encoded.len());
    for c in encoded.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        "index".to_string()
    } else {
        out
    }
}

/// The extensionless import specifier from `from_dir` to `to_file`, as a
/// forward-slash relative path (`<out>/.oxide/types` →
/// `<root>/routes/blog/[slug]/page.server.ts` →
/// `../../routes/blog/[slug]/page.server`). A result that does not start
/// with `..` is prefixed with `./` so TS never treats it as a package.
fn relative_import(from_dir: &Path, to_file: &Path) -> String {
    let from: Vec<_> = from_dir.components().collect();
    let to: Vec<_> = to_file.components().collect();
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<String> = Vec::new();
    for _ in &from[common..] {
        parts.push("..".to_string());
    }
    for c in &to[common..] {
        parts.push(c.as_os_str().to_string_lossy().to_string());
    }
    if parts.is_empty() {
        parts.push(".".to_string());
    }
    let joined = parts.join("/");
    if let Some(stripped) = joined.strip_suffix(".ts") {
        return stripped.to_string();
    }
    joined
}

/// V2-E02: whether a `page.server.ts` source declares `searchSchema` as a
/// `const` export — the Standard Schema value shape typegen can delegate
/// inference to. A `function` export is NOT a schema value (a value with
/// a `~standard` property is; a bare function is not) and a longer name
/// (`searchSchemaV2`) is a different binding — the token boundary matters.
#[must_use]
pub fn declares_search_schema(source: &str) -> bool {
    source.lines().any(|line| {
        let t = line.trim_start();
        t.strip_prefix("export const searchSchema")
            .is_some_and(|rest| {
                let after = rest.trim_start();
                // `= s.object(…)` (an initializer), `: SomeType = …` (a typed
                // initializer), or a bare end — but never another identifier
                // character, which would make this a longer binding name.
                after.is_empty() || after.starts_with('=') || after.starts_with(':')
            })
    })
}

/// V2-F19: whether a `page.server.ts` source declares `permissions` as a
/// `const` export — the per-route capability grant (`{ net, env, fs }`).
///
/// Mirrors [`declares_search_schema`] exactly: line-based,
/// `strip_prefix` + a token-boundary check so a longer name (such as
/// `permissionsV2` or `permissionsPolicy`) or a `function` export does not
/// match. The scan is token-boundary honest (the same precedent
/// [`declares_search_schema`] sets) — never a regex over the source.
#[must_use]
pub fn declares_permissions(source: &str) -> bool {
    source.lines().any(|line| {
        let t = line.trim_start();
        t.strip_prefix("export const permissions")
            .is_some_and(|rest| {
                let after = rest.trim_start();
                // `= { net, env, fs }` (an initializer), `: PermType = …`
                // (a typed initializer), or a bare end — but never another
                // identifier character (a longer binding name).
                after.is_empty() || after.starts_with('=') || after.starts_with(':')
            })
    })
}

/// `fmt::Write` to a `String` is infallible; every generated-type append
/// goes through `write!` so the emitters read like the code they produce.
fn w(dts: &mut String, args: std::fmt::Arguments<'_>) {
    use std::fmt::Write as _;
    dts.write_fmt(args).expect("String writes are infallible");
}

/// The non-empty `OxideRoutes` union, `RouteParams`, `LoaderEvent`,
/// `LoaderInput` and `href` overload declarations (§8.3, §16.4).
fn push_route_type_decls(
    dts: &mut String,
    rows: &[RouteRow],
    locales: Option<&[String]>,
    default_locale: Option<&str>,
) {
    w(dts, format_args!("export type OxideRoutes =\n"));
    // TS union members are `|`-separated; only the LAST member carries
    // the statement's terminating `;` (a `;` after every member is a
    // syntax error and broke `tsc` on the generated file).
    let last = rows.len() - 1;
    for (i, row) in rows.iter().enumerate() {
        let lit = ts_lit(&row.ts);
        if i == last {
            w(dts, format_args!("  | {lit};\n"));
        } else {
            w(dts, format_args!("  | {lit}\n"));
        }
    }
    w(dts, format_args!("\nexport type RouteParams = {{\n"));
    for row in rows {
        let key = ts_key(&row.ts);
        let val = params_object(&row.params);
        w(dts, format_args!("  {key}: {val};\n"));
    }
    w(dts, format_args!("}};\n"));
    // §8.3: loaders receive the request's parsed search params
    // (URLSearchParams-like: a repeated key becomes `string[]`).
    w(
        dts,
        format_args!("\nexport type LoaderSearchParams = Record<string, string | string[]>;\n"),
    );
    // §8.3 / §9.1: the `load(event)` input per route — route identity,
    // params, parsed search params, url and method. V2-E02: a route whose
    // `page.server.ts` declares `export const searchSchema` additionally
    // carries `search` — the VALIDATED dimension, typed through delegated
    // inference (`S.InferOutput<typeof searchSchema>`); the raw record
    // stays available as `searchParams` on every route.
    w(dts, format_args!("\nexport type LoaderEvent = {{\n"));
    for row in rows {
        let lit = ts_lit(&row.ts);
        let key = ts_key(&row.ts);
        let val = params_object(&row.params);
        w(dts, format_args!("  {key}: {{\n"));
        w(dts, format_args!("    route: {lit};\n"));
        w(dts, format_args!("    params: {val};\n"));
        if row.search {
            w(
                dts,
                format_args!("    search: S.InferOutput<typeof {}>;\n", row.import),
            );
        }
        w(dts, format_args!("    searchParams: LoaderSearchParams;\n"));
        w(dts, format_args!("    url: string;\n"));
        w(dts, format_args!("    method: string;\n"));
        w(dts, format_args!("  }};\n"));
    }
    w(dts, format_args!("}};\n"));
    w(
        dts,
        format_args!("\nexport type LoaderInput<R extends OxideRoutes> = LoaderEvent[R];\n"),
    );
    // V2-E02: the per-route search dimension as a named map (the tree's
    // `RouteParams`/`RouteData` pattern): the validated output for
    // declaring routes, the raw record for the rest. Only when at least
    // one route declares — schema-less projects keep their pre-E02 bytes.
    if rows.iter().any(|r| r.search) {
        w(dts, format_args!("\nexport type RouteSearch = {{\n"));
        for row in rows {
            let key = ts_key(&row.ts);
            if row.search {
                w(
                    dts,
                    format_args!("  {key}: S.InferOutput<typeof {}>;\n", row.import),
                );
            } else {
                w(dts, format_args!("  {key}: LoaderSearchParams;\n"));
            }
        }
        w(dts, format_args!("}};\n"));
    }
    push_href_overloads(dts, rows, locales, default_locale);
}

/// The per-route `href` overload declarations (§8.3, SPEC-16.4, V2-E02):
/// the search-less forms first, then the typed-search options as an
/// ADDITIONAL overload (the search-less forms resolve first, so existing
/// call sites keep compiling), the i18n locale last when enabled.
fn push_href_overloads(
    dts: &mut String,
    rows: &[RouteRow],
    locales: Option<&[String]>,
    default_locale: Option<&str>,
) {
    // SPEC-16.4 / §16-D: emit a `locale` variant of each `href`
    // overload when the project has i18n enabled. The locale parameter
    // sits LAST so an existing `href('/blog', {slug})` call still
    // compiles — no breaking change to non-i18n projects.
    let locales_literal: Option<String> = locales
        .filter(|l| !l.is_empty())
        .map(|l| l.iter().map(|s| ts_lit(s)).collect::<Vec<_>>().join(" | "));
    let default_literal: Option<String> = default_locale.map(ts_lit);
    for row in rows {
        let lit = ts_lit(&row.ts);
        let val = params_object(&row.params);
        if row.params.is_empty() {
            w(
                dts,
                format_args!("export declare function href(route: {lit}): string;\n"),
            );
            if let Some(loc) = &locales_literal {
                w(
                    dts,
                    format_args!(
                        "export declare function href(route: {lit}, locale: {loc}): string;\n"
                    ),
                );
            }
        } else {
            w(
                dts,
                format_args!(
                    "export declare function href(route: {lit}, params: {val}): string;\n"
                ),
            );
            if let Some(loc) = &locales_literal {
                w(
                    dts,
                    format_args!(
                        "export declare function href(route: {lit}, params: {val}, locale: {loc}): string;\n"
                    ),
                );
            }
        }
        // V2-E02: a declaring route's `href` gains the typed search
        // options — an ADDITIONAL overload (the search-less forms above
        // still resolve first, so existing call sites keep compiling);
        // the locale, when i18n is on, stays the last parameter.
        if row.search {
            let opts = format!(
                "opts?: {{ search?: Partial<S.InferOutput<typeof {}>>; hash?: string }}",
                row.import
            );
            if row.params.is_empty() {
                w(
                    dts,
                    format_args!("export declare function href(route: {lit}, {opts}): string;\n"),
                );
                if let Some(loc) = &locales_literal {
                    w(
                        dts,
                        format_args!(
                            "export declare function href(route: {lit}, {opts}, locale: {loc}): string;\n"
                        ),
                    );
                }
            } else {
                w(
                    dts,
                    format_args!(
                        "export declare function href(route: {lit}, params: {val}, {opts}): string;\n"
                    ),
                );
                if let Some(loc) = &locales_literal {
                    w(
                        dts,
                        format_args!(
                            "export declare function href(route: {lit}, params: {val}, {opts}, locale: {loc}): string;\n"
                        ),
                    );
                }
            }
        }
    }
    // If i18n is enabled, also export a `Locale` union + `DefaultLocale`
    // alias for the project to reference directly.
    if let (Some(loc), Some(def)) = (&locales_literal, &default_literal) {
        w(dts, format_args!("\nexport type Locale = {loc};\n"));
        w(dts, format_args!("export type DefaultLocale = {def};\n"));
    }
}

/// SPEC-09: per-route loader data. A `page.server.ts` that exports
/// `export type LoaderData = …` contributes that type; a route with no
/// annotation is `unknown` (honest — we do not infer from arbitrary TS).
fn push_route_data(dts: &mut String, rows: &[RouteRow]) {
    w(dts, format_args!("\nexport type RouteData = {{\n"));
    for row in rows {
        let data_ty = std::fs::read_to_string(&row.server)
            .ok()
            .and_then(|src| {
                // A user-declared `export type LoaderData = X;` names X.
                src.lines().find_map(|l| {
                    let t = l.trim();
                    t.strip_prefix("export type LoaderData").and_then(|r| {
                        r.split_once('=')
                            .map(|(_, x)| x.trim().trim_end_matches(';').to_string())
                    })
                })
            })
            .unwrap_or_else(|| "unknown".to_string());
        let key = ts_key(&row.ts);
        w(dts, format_args!("  {key}: {data_ty};\n"));
    }
    w(dts, format_args!("}};\n"));
}

/// The typegen rows: URL-addressable entries sorted by (pattern, id), each
/// with its resolved server module and the V2-E02 search dimension. The
/// server path resolves from the entry's OWN file (re-finding by encoded
/// pattern could grab a same-pattern sibling — SPEC-09 follow-up).
fn build_rows(tree: &RouteTree, routes_root: Option<&Path>, types_dir: &Path) -> Vec<RouteRow> {
    // Deterministic nav routes: URL-addressable entries sorted by (pattern, id).
    let mut nav: Vec<&RouteEntry> = tree.entries.iter().filter(|e| e.matchable()).collect();
    nav.sort_by(|a, b| {
        pattern_encoded(&a.segments)
            .cmp(&pattern_encoded(&b.segments))
            .then_with(|| a.id.0.cmp(&b.id.0))
    });
    // (ts pattern, encoded pattern, params, sibling `page.server.ts` path).
    // The server path is resolved from the row's OWN entry: re-finding the
    // entry by encoded pattern could grab a same-pattern sibling (a `(group)`
    // duplicate, or a layout at the same depth), which made per-route
    // `LoaderData` extraction miss (SPEC-09 follow-up). V2-E02: each row
    // also carries the `searchSchema` declaration flag and the delegated
    // import name/path.
    let mut rows: Vec<RouteRow> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for e in nav {
        let ts = pattern_ts(&e.segments);
        if seen.insert(ts.clone()) {
            // `RouteEntry.file` is routes-root-relative; join the root when
            // the caller supplied one (`typegen_with_root`).
            let rel = e.file.with_file_name("page.server.ts");
            let server = match routes_root {
                Some(root) => root.join(&rel),
                None => rel,
            };
            // V2-E02: the scan is the source of truth — a `page.server.ts`
            // that declares `export const searchSchema` delegates its
            // search dimension to TypeScript's inference of the value.
            let search = routes_root
                .is_some()
                .then(|| std::fs::read_to_string(&server).ok())
                .flatten()
                .is_some_and(|src| declares_search_schema(&src));
            rows.push(RouteRow {
                import: format!("s_{}", import_name(&pattern_encoded(&e.segments))),
                import_path: String::new(),
                ts,
                params: param_names(&e.segments),
                server,
                search,
            });
        }
    }
    // The import path needs the types dir (resolved below), so it is
    // filled after `types_dir` exists.
    for row in &mut rows {
        if row.search {
            row.import_path = relative_import(types_dir, &row.server);
        }
    }
    rows
}

/// The `oxide routes` manifest rows (§19.1) — every entry, sorted, with the
/// V2-E02 `hasSearchSchema` flag from the same source-of-truth scan.
fn json_rows_for(tree: &RouteTree, routes_root: Option<&Path>) -> Vec<serde_json::Value> {
    // Machine-readable manifest for `oxide routes` (§19.1): every entry, sorted.
    let mut all: Vec<&RouteEntry> = tree.entries.iter().collect();
    all.sort_by(|a, b| {
        pattern_encoded(&a.segments)
            .cmp(&pattern_encoded(&b.segments))
            .then_with(|| a.id.0.cmp(&b.id.0))
    });
    let json_rows: Vec<serde_json::Value> = all
        .iter()
        .map(|e| {
            // V2-E02: the same source-of-truth scan the d.ts rows used —
            // the entry's own server module decides the flag.
            let server = e.file.with_file_name("page.server.ts");
            let server = match routes_root {
                Some(root) => root.join(&server),
                None => server,
            };
            let has_search =
                std::fs::read_to_string(&server).is_ok_and(|src| declares_search_schema(&src));
            serde_json::json!({
                "id": e.id.0,
                "pattern": pattern_encoded(&e.segments),
                "params": param_names(&e.segments),
                "kind": kind_str(&e.kind),
                "renderMode": e.render_mode,
                "tags": e.tags,
                "slot": e.slot,
                "hasServerModule": e.has_server_module,
                "hasSearchSchema": has_search,
            })
        })
        .collect();
    json_rows
}

pub(crate) fn typegen_impl(
    tree: &RouteTree,
    out_dir: &Path,
    routes_root: Option<&Path>,
    locales: Option<&[String]>,
    default_locale: Option<&str>,
) -> Result<String> {
    let types_dir = out_dir.join(".oxide").join("types");
    fs::create_dir_all(&types_dir).map_err(|e| {
        ferr(
            "RTR-200",
            format!(
                "cannot create typegen directory {}: {e}",
                types_dir.display()
            ),
            "check write permissions for the output directory",
        )
    })?;

    let rows: Vec<RouteRow> = build_rows(tree, routes_root, &types_dir);

    let mut dts = String::new();
    dts.push_str("// Generated by oxide-fw-router typegen (spec §8.3). DO NOT EDIT.\n");
    if rows.iter().any(|r| r.search) {
        dts.push_str("import type { StandardSchemaV1 as S } from '@standard-schema/spec';\n");
        for row in &rows {
            if row.search {
                let line = format!(
                    "import type {{ searchSchema as {} }} from '{}';\n",
                    row.import, row.import_path
                );
                dts.push_str(&line);
            }
        }
    }
    dts.push('\n');
    if rows.is_empty() {
        dts.push_str("export type OxideRoutes = never;\n");
        dts.push_str("\nexport type RouteParams = Record<string, never>;\n");
        // §8.3: no routes — the loader-event map is empty, but the search
        // params alias still exists for user annotations.
        dts.push_str("\nexport type LoaderSearchParams = Record<string, string | string[]>;\n");
        dts.push_str("\nexport type LoaderEvent = Record<never, never>;\n");
        dts.push_str("\nexport type LoaderInput<R extends OxideRoutes> = LoaderEvent[R];\n");
        dts.push_str("\nexport declare function href(route: string): string;\n");
    } else {
        push_route_type_decls(&mut dts, &rows, locales, default_locale);
    }

    // SPEC-09: per-route loader data. A `page.server.ts` that exports
    // `export type LoaderData = …` contributes that type; a route with no
    // annotation is `unknown` (honest — we do not infer from arbitrary TS).
    push_route_data(&mut dts, &rows);
    dts.push_str("};\n");
    dts.push_str(
        "\nexport type PageProps<R extends OxideRoutes> = {\n  data: RouteData[R];\n  params: RouteParams[R];\n};\n",
    );

    dts.push_str("\ndeclare module \"oxide\" {\n");
    dts.push_str("  export type Routes = OxideRoutes;\n");
    dts.push_str("  export type Params<R extends OxideRoutes> = RouteParams[R];\n");
    dts.push_str("  export type Data<R extends OxideRoutes> = RouteData[R];\n");
    dts.push_str("  export type Input<R extends OxideRoutes> = LoaderInput<R>;\n");
    // V2-E02: the per-route search accessor — only when at least one
    // route declares (the same gate as the `RouteSearch` map).
    if rows.iter().any(|r| r.search) {
        dts.push_str("  export type Search<R extends OxideRoutes> = RouteSearch[R];\n");
    }
    // V2-E02: the per-route search accessor (validated output for
    // declaring routes, the raw record otherwise) — same any-declared gate
    // as the map above.
    if rows.iter().any(|r| r.search) {
        dts.push_str("  export type Search<R extends OxideRoutes> = RouteSearch[R];\n");
    }
    dts.push_str("}\n");

    let dts_path = types_dir.join("routes.d.ts");
    fs::write(&dts_path, &dts).map_err(|e| {
        ferr(
            "RTR-200",
            format!("cannot write {}: {e}", dts_path.display()),
            "check write permissions for the types directory",
        )
    })?;

    let json_rows = json_rows_for(tree, routes_root);
    let json = serde_json::to_string_pretty(&json_rows).expect("json rows serialize");
    let json_path = types_dir.join("routes.json");
    fs::write(&json_path, json + "\n").map_err(|e| {
        ferr(
            "RTR-200",
            format!("cannot write {}: {e}", json_path.display()),
            "check write permissions for the types directory",
        )
    })?;

    Ok(dts_path.display().to_string())
}

fn params_object(params: &[String]) -> String {
    if params.is_empty() {
        "Record<string, never>".to_string()
    } else {
        format!(
            "{{ {} }}",
            params
                .iter()
                .map(|p| format!("{p}: string"))
                .collect::<Vec<_>>()
                .join("; ")
        )
    }
}

pub(crate) fn table_impl(tree: &RouteTree) -> Vec<(String, String, Vec<String>)> {
    let mut rows: Vec<(String, String, Vec<String>)> = tree
        .entries
        .iter()
        .map(|e| {
            (
                pattern_encoded(&e.segments),
                kind_str(&e.kind).to_string(),
                e.tags.clone(),
            )
        })
        .collect();
    rows.sort();
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RouteId, RouteKind};

    fn entry(id: &str, kind: RouteKind, segments: &[&str]) -> RouteEntry {
        RouteEntry {
            id: RouteId(id.to_string()),
            kind,
            segments: segments
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            file: format!("{id}.tsx").into(),
            render_mode: None,
            tags: Vec::new(),
            has_server_module: false,
            has_search_schema: false,
            slot: None,
            needs_parent: false,
            live: None,
            priority: None,
        }
    }

    fn tree(entries: Vec<RouteEntry>) -> RouteTree {
        let mut t = RouteTree::new();
        for e in entries {
            t.insert(e);
        }
        t
    }

    #[test]
    fn typegen_writes_dts_and_json_and_returns_path() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tree(vec![
            entry("routes/page", RouteKind::Page, &[]),
            entry(
                "routes/blog/[slug]/page",
                RouteKind::Page,
                &["blog", ":slug"],
            ),
            entry("routes/api/route", RouteKind::Endpoint, &["api"]),
        ]);
        let dts_path = t.typegen(tmp.path()).unwrap();
        // Build the expected path the same way the implementation builds
        // `dts_path` (`.oxide` -> `types` -> `routes.d.ts`, one `.join` per
        // component). A single `.join(".oxide/types/routes.d.ts")` call
        // embeds the forward slashes in one path segment, which on Windows
        // ends up in `display()` as mixed `.oxide/types\routes.d.ts` — the
        // implementation's per-component joins produce uniform backslashes.
        // Path *equality* is separator-insensitive, but string comparison
        // (what the assertion does) is not, so build the reference the same
        // way as the code and the assertion holds on every OS.
        let expected = tmp.path().join(".oxide").join("types").join("routes.d.ts");
        assert_eq!(dts_path, expected.display().to_string());
        let dts = fs::read_to_string(&dts_path).unwrap();
        assert!(dts.contains("export type OxideRoutes"));
        assert!(
            dts.contains("`/blog/${string}`"),
            "param interpolates as template literal"
        );
        assert!(dts.contains("{ slug: string }"));
        assert!(dts.contains("export declare function href"));
        assert!(
            dts.contains("declare module \"oxide\""),
            "module augmentation is emitted"
        );
        let json_path = tmp.path().join(".oxide/types/routes.json");
        assert!(
            json_path.exists(),
            "routes.json is the machine-readable companion"
        );
    }

    #[test]
    fn typegen_is_deterministic_across_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tree(vec![
            entry("routes/blog/page", RouteKind::Page, &["blog"]),
            entry(
                "routes/blog/[slug]/page",
                RouteKind::Page,
                &["blog", ":slug"],
            ),
            entry(
                "routes/docs/[...rest]/page",
                RouteKind::Page,
                &["docs", "*rest"],
            ),
        ]);
        let one = t.typegen(tmp.path().join("one").as_path()).unwrap();
        let two = t.typegen(tmp.path().join("two").as_path()).unwrap();
        assert_eq!(
            fs::read(one).unwrap(),
            fs::read(two).unwrap(),
            "two runs are byte-equal"
        );
        let j1 = tmp.path().join("one/.oxide/types/routes.json");
        let j2 = tmp.path().join("two/.oxide/types/routes.json");
        assert_eq!(fs::read(j1).unwrap(), fs::read(j2).unwrap());
    }

    #[test]
    fn typegen_snapshot_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tree(vec![
            entry("routes/blog/page", RouteKind::Page, &["blog"]),
            entry(
                "routes/blog/[slug]/page",
                RouteKind::Page,
                &["blog", ":slug"],
            ),
        ]);
        let dts = fs::read_to_string(t.typegen(tmp.path()).unwrap()).unwrap();
        let mut lines = dts.lines();
        assert!(lines.any(|l| l == "export type OxideRoutes ="));
        // Only the LAST union member carries the `;` (a `;` after every
        // member is a TS syntax error in the generated file).
        assert!(lines.any(|l| l == "  | \"/blog\""));
        assert!(lines.any(|l| l == "  | `/blog/${string}`;"));
        assert!(dts.contains(
            "export declare function href(route: `/blog/${string}`, params: { slug: string }): string;"
        ));
    }

    #[test]
    fn loader_event_types_include_search_params() {
        // §8.3: every route's loader event carries the parsed search params
        // (URLSearchParams-like) next to its params, exposed through the
        // `LoaderEvent` map and the `LoaderInput<R>`/`Input<R>` aliases.
        let tmp = tempfile::tempdir().unwrap();
        let t = tree(vec![
            entry("routes/blog/page", RouteKind::Page, &["blog"]),
            entry(
                "routes/blog/[slug]/page",
                RouteKind::Page,
                &["blog", ":slug"],
            ),
        ]);
        let dts = fs::read_to_string(t.typegen(tmp.path()).unwrap()).unwrap();
        assert!(
            dts.contains("export type LoaderSearchParams = Record<string, string | string[]>;"),
            "URLSearchParams-like search params alias is emitted"
        );
        assert!(dts.contains("export type LoaderInput<R extends OxideRoutes> = LoaderEvent[R];"));
        assert!(dts.contains("export type Input<R extends OxideRoutes> = LoaderInput<R>;"));
        assert!(dts.contains(
            "  \"/blog\": {\n    route: \"/blog\";\n    params: Record<string, never>;\n    searchParams: LoaderSearchParams;\n    url: string;\n    method: string;\n  };"
        ));
        assert!(dts.contains(
            "  [k: `/blog/${string}`]: {\n    route: `/blog/${string}`;\n    params: { slug: string };\n    searchParams: LoaderSearchParams;\n    url: string;\n    method: string;\n  };"
        ));
    }

    #[test]
    fn route_data_reads_page_server_annotation_with_root() {
        // SPEC-09 follow-up: with a routes root, the per-route `LoaderData`
        // annotation is read from the row's own entry file (the scanner
        // stores `file` routes-root-relative); a route without an annotation
        // stays `unknown`.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("src/routes");
        fs::create_dir_all(root.join("blog/[slug]")).unwrap();
        fs::create_dir_all(root.join("about")).unwrap();
        fs::write(
            root.join("blog/[slug]/page.server.ts"),
            "export type LoaderData = { title: string };\n",
        )
        .unwrap();
        fs::write(
            root.join("about/page.server.ts"),
            "export const load = () => ({});\n",
        )
        .unwrap();

        let mut annotated = entry(
            "routes/blog/[slug]/page",
            RouteKind::Page,
            &["blog", ":slug"],
        );
        annotated.file = "blog/[slug]/page.tsx".into();
        let mut plain = entry("routes/about/page", RouteKind::Page, &["about"]);
        plain.file = "about/page.tsx".into();
        let t = tree(vec![annotated, plain]);
        let dts = fs::read_to_string(t.typegen_with_root(tmp.path(), &root).unwrap()).unwrap();
        assert!(
            dts.contains("[k: `/blog/${string}`]: { title: string };"),
            "annotated route contributes its LoaderData type"
        );
        assert!(
            dts.contains("\"/about\": unknown;"),
            "route without the annotation stays unknown"
        );
    }

    #[test]
    fn route_data_uses_the_rows_own_entry_on_duplicate_patterns() {
        // Two entries can share a URL pattern (a `(group)` page beside a
        // plain one). The old lookup re-found the entry by encoded pattern
        // and could read the sibling's file; each row must read its own
        // entry's `page.server.ts`.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("(admin)/blog")).unwrap();
        fs::create_dir_all(root.join("blog")).unwrap();
        fs::write(
            root.join("(admin)/blog/page.server.ts"),
            "export type LoaderData = { admin: true };\n",
        )
        .unwrap();
        fs::write(
            root.join("blog/page.server.ts"),
            "export type LoaderData = { plain: true };\n",
        )
        .unwrap();

        let mut plain = entry("routes/blog/page", RouteKind::Page, &["blog"]);
        plain.file = "blog/page.tsx".into();
        let mut admin = entry("routes/(admin)/blog/page", RouteKind::Page, &["blog"]);
        admin.file = "(admin)/blog/page.tsx".into();
        // Insertion order puts `plain` first — the old find-by-pattern picked
        // ITS file; the nav sort (`(admin)` < `blog` by id) gives the row to
        // the grouped entry.
        let t = tree(vec![plain, admin]);
        let dts = fs::read_to_string(t.typegen_with_root(tmp.path(), root).unwrap()).unwrap();
        assert!(
            dts.contains("\"/blog\": { admin: true };"),
            "row reads its own entry's server module"
        );
        assert!(!dts.contains("{ plain: true }"));
    }

    #[test]
    fn routes_json_shape_is_machine_readable() {
        let tmp = tempfile::tempdir().unwrap();
        let mut t = tree(vec![
            entry("routes/blog/page", RouteKind::Page, &["blog"]),
            entry(
                "routes/blog/[slug]/page",
                RouteKind::Page,
                &["blog", ":slug"],
            ),
        ]);
        t.entries[0].render_mode = Some("isr".to_string());
        t.entries[0].tags = vec!["a".to_string()];
        t.entries[0].has_server_module = true;
        let json = fs::read_to_string(tmp.path().join(".oxide/types/routes.json"));
        assert!(json.is_err(), "json not written before typegen runs");
        t.typegen(tmp.path()).unwrap();
        let json = fs::read_to_string(tmp.path().join(".oxide/types/routes.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let rows = v.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        let blog = rows
            .iter()
            .find(|r| r["id"] == "routes/blog/page")
            .expect("blog row");
        assert_eq!(blog["pattern"], "/blog");
        assert_eq!(blog["kind"], "page");
        assert_eq!(blog["renderMode"], "isr");
        assert_eq!(blog["params"], serde_json::json!([]));
        assert_eq!(blog["tags"], serde_json::json!(["a"]));
        assert_eq!(blog["hasServerModule"], serde_json::json!(true));
        let slug = rows
            .iter()
            .find(|r| r["id"] == "routes/blog/[slug]/page")
            .unwrap();
        assert_eq!(slug["pattern"], "/blog/:slug");
        assert_eq!(slug["params"], serde_json::json!(["slug"]));
    }

    #[test]
    fn catchall_and_constraint_patterns_render_in_both_notations() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tree(vec![
            entry(
                "routes/docs/[...rest]/page",
                RouteKind::Page,
                &["docs", "*rest"],
            ),
            entry(
                "routes/files/[name]{[a-z]+\\.md}/page",
                RouteKind::Page,
                &["files", ":name{[a-z]+\\.md}"],
            ),
            entry("routes/[[...p]]/page", RouteKind::Page, &["*?p"]),
        ]);
        let dts = fs::read_to_string(t.typegen(tmp.path()).unwrap()).unwrap();
        assert!(dts.contains("`/docs/${string}`"));
        assert!(
            dts.contains("`/files/${string}`"),
            "constraints are hidden from TS types"
        );
        assert!(dts.contains("{ name: string }"));
        assert!(dts.contains("{ rest: string }"));
        assert!(dts.contains("{ p: string }"));
        let json = fs::read_to_string(tmp.path().join(".oxide/types/routes.json")).unwrap();
        assert!(json.contains("/docs/*rest"));
        // serde_json escapes the backslash in the regex constraint.
        assert!(json.contains(r"/files/:name{[a-z]+\\.md}"));
        assert!(json.contains("/*?p"));
    }

    #[test]
    fn table_lists_every_entry_sorted_by_pattern() {
        let mut t = tree(vec![
            entry(
                "routes/blog/[slug]/page",
                RouteKind::Page,
                &["blog", ":slug"],
            ),
            entry("routes/api/route", RouteKind::Endpoint, &["api"]),
            entry("routes/layout", RouteKind::Layout, &[]),
            entry("routes/blog/page", RouteKind::Page, &["blog"]),
        ]);
        t.entries[3].tags = vec!["x".to_string()];
        let rows = t.table();
        let patterns: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(
            patterns,
            vec!["/", "/api", "/blog", "/blog/:slug"],
            "sorted, layouts included"
        );
        assert_eq!(rows[2].1, "page");
        assert_eq!(rows[2].2, vec!["x".to_string()]);
    }

    #[test]
    fn href_gains_locale_overload_with_i18n() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tree(vec![
            entry("routes/index/page", RouteKind::Page, &[]),
            entry("routes/about/page", RouteKind::Page, &["about"]),
        ]);
        let locales = vec!["en".to_string(), "fr".to_string(), "pt-BR".to_string()];
        let dts_path = t
            .typegen_with_i18n(tmp.path(), Some(&locales), Some("en"))
            .unwrap();
        let dts = std::fs::read_to_string(&dts_path).unwrap();
        // Locale union emitted.
        assert!(
            dts.contains(r#"export type Locale = "en" | "fr" | "pt-BR";"#),
            "{dts}"
        );
        assert!(
            dts.contains(r#"export type DefaultLocale = "en";"#),
            "{dts}"
        );
        // href gains a locale parameter on both no-params and with-params routes.
        assert!(
            dts.contains(r#"href(route: "/", locale: "en" | "fr" | "pt-BR"): string"#),
            "{dts}"
        );
        assert!(
            dts.contains(r#"href(route: "/about", locale: "en" | "fr" | "pt-BR"): string"#),
            "{dts}"
        );
    }

    #[test]
    fn href_has_no_locale_overload_without_i18n() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tree(vec![entry("routes/index/page", RouteKind::Page, &[])]);
        let dts_path = t.typegen(tmp.path()).unwrap();
        let dts = std::fs::read_to_string(&dts_path).unwrap();
        assert!(!dts.contains("export type Locale"), "{dts}");
        assert!(!dts.contains("locale:"), "{dts}");
    }
}
