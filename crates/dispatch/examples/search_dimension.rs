//! V2-E02 tail walkthrough: the declared search dimension. A route whose
//! `page.server.ts` declares a `searchSchema` reads its search as cache-key
//! dimensions (§V2-E02; base spec §10.1 "search params not declared as
//! cache keys"). The dispatch route stage folds the request's query pairs —
//! sorted, raw-spelled, repeats kept — into the §11 L0 params spelling via
//! [`oxide_fw_dispatch::url::search_dimension`], so a search-carrying
//! request keys separately from the canonical (seeded) entry while the
//! canonical request keeps its byte-identical pre-E02 key. Run:
//! `cargo run -p oxide-fw-dispatch --example search_dimension`.

use oxide_fw_dispatch::url::search_dimension;

/// Mirrors the CLI's `l0_cache::params_with_search_dimension` (dispatch cannot
/// depend on the CLI — that would be a cycle).
fn params_with_search_dimension(params: &str, search: Option<&str>) -> String {
    match search {
        None => params.to_string(),
        Some(dim) if dim.is_empty() => params.to_string(),
        Some(dim) if params.is_empty() => dim.to_string(),
        Some(dim) => format!("{params}&{dim}"),
    }
}

fn main() {
    let urls = [
        "/blog/oxide",
        "/blog/oxide?page=2",
        "/blog/oxide?b=2&a=1",
        "/blog/oxide?a=1&b=2",
        "/blog/oxide?tag=oxide&tag=web&flag",
        "/blog/oxide?q=a%26b#top",
    ];
    for url in urls {
        let dim = search_dimension(url);
        // The route stage's fold: the path params spelling first (a
        // `/blog/[slug]` request carries `slug=oxide`), then the dimension.
        let params = match dim.as_deref() {
            None => "slug=oxide".to_string(),
            Some(d) => params_with_search_dimension("slug=oxide", Some(d)),
        };
        println!("{url}");
        println!("  dimension: {dim:?}");
        println!("  l0 params: {params}");
    }
}
