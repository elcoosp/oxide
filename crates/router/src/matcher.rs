//! Matcher (spec §8.2): priority static > param > optional > catch-all, percent-decoded
//! params, layout chains, and i18n-prefix behavior (§16.4).

use std::borrow::Cow;
use std::collections::BTreeMap;
#[cfg(feature = "regex")]
use std::collections::HashMap;
#[cfg(feature = "regex")]
use std::sync::{OnceLock, RwLock};

// V2-E09: the `:name{regex}` param-constraint path is behind the `regex`
// feature (default on); the wasm32 edge build disables it and
// [`constraint_ok`] treats a constrained param as a superset match.
#[cfg(feature = "regex")]
use regex::Regex;
use smallvec::SmallVec;

use crate::segment::{SegKind, classify, percent_decode, seg_priority, split_path, split_raw_path};
use crate::{MatchRef, MatchResult, RouteEntry, RouteId, RouteKind, RouteTree};

type BestMatch = (usize, i64, Vec<u8>, usize, BTreeMap<String, String>);

/// Uniform read-only view over owned [`RouteEntry`] and the rkyv-archived entry type,
/// so one matcher serves both the in-memory tree and the memory-mapped archive (§8.2).
pub(crate) trait EntryLike {
    fn id_str(&self) -> &str;
    fn kind(&self) -> RouteKind;
    fn seg_len(&self) -> usize;
    fn seg(&self, i: usize) -> &str;
    fn slot(&self) -> Option<&str>;

    /// Only pages without a slot marker and endpoints are URL-addressable (§8.5).
    fn matchable(&self) -> bool {
        (matches!(self.kind(), RouteKind::Page) && self.slot().is_none())
            || matches!(self.kind(), RouteKind::Endpoint)
    }
}

impl EntryLike for RouteEntry {
    fn id_str(&self) -> &str {
        &self.id.0
    }
    fn kind(&self) -> RouteKind {
        self.kind.clone()
    }
    fn seg_len(&self) -> usize {
        self.segments.len()
    }
    fn seg(&self, i: usize) -> &str {
        &self.segments[i]
    }
    fn slot(&self) -> Option<&str> {
        self.slot.as_deref()
    }
}

pub(crate) fn match_impl(tree: &RouteTree, path: &str) -> Option<MatchResult> {
    // V2-B02: the owned-tree hot path goes through the candidate index and the
    // allocation-free scorer; `match_path` keeps its owned shape for callers.
    let m = match_ref_impl(tree, path)?;
    let route = m.route.clone();
    Some(MatchResult {
        layout_chain: tree.layout_chain_cached(&route.id.0),
        params: m
            .params
            .into_iter()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect(),
        route,
        score: m.score,
    })
}

/// V2-B02: allocation-free match over the candidate index. Returns the winning
/// entry by reference plus borrowed captures (owned only for catch-all joins
/// and for URLs carrying percent-escapes, where decoded captures are materialized).
pub(crate) fn match_ref_impl<'a>(tree: &'a RouteTree, path: &'a str) -> Option<MatchRef<'a>> {
    let (segs, escaped) = match_segments(path);
    let index = tree.candidate_index();
    let mut cands = SmallVec::<[u32; 16]>::new();
    // Owned trees are immutable between inserts (which invalidate the index),
    // so the candidate set is an exact superset and no linear fallback is
    // needed.
    index.candidates(&segs, escaped, &mut cands);
    let (idx, params, score) = match_candidates_ref(&tree.entries, &cands, &segs, escaped)?;
    Some(MatchRef {
        route: &tree.entries[idx],
        params,
        score,
    })
}

/// URL segments for matching: always the raw (borrowed) pieces of `path`, plus
/// whether any of them carries a percent-escape. When `escaped` is `false` the
/// raw form is byte-identical to the decoded form, so comparison and captures
/// stay borrowed; when `true`, the scorer decodes per segment exactly where it
/// compares or captures — semantically identical to [`split_path`], which
/// splits first and decodes each piece (`%2F` never splits).
pub(crate) fn match_segments(path: &str) -> (Segments<'_>, bool) {
    let raw = split_raw_path(path);
    let escaped = raw.iter().any(|s| s.contains('%'));
    (raw, escaped)
}

/// V2-B02: borrowed captures from the exact scorer — `(name, value)` pairs.
pub(crate) type Captures<'a> = SmallVec<[(Cow<'a, str>, Cow<'a, str>); 4]>;

/// V2-B02: the raw URL segment split.
pub(crate) type Segments<'a> = SmallVec<[&'a str; 8]>;

/// V2-B02: run the exact scorer over candidate entries only. Candidates must
/// be ascending (original order) so tie-breaking matches the linear oracle.
pub(crate) fn match_candidates_ref<'a, 'e, E: EntryLike>(
    entries: &'e [E],
    cands: &[u32],
    url: &[&'a str],
    escaped: bool,
) -> Option<(usize, Captures<'a>, i64)>
where
    'e: 'a,
{
    let mut best: Option<(usize, i64, Captures<'a>)> = None;
    for &i in cands {
        let e = &entries[i as usize];
        if !e.matchable() {
            continue;
        }
        let mut acc = SmallVec::<[(Cow<'a, str>, Cow<'a, str>); 4]>::new();
        if let Some(score) = match_entry_ref(e, 0, 0, url, escaped, &mut acc) {
            // Lazily compared per-position priorities: no `Vec<u8>` per candidate
            // (lexicographic semantics identical to the oracle's `Vec` compare).
            let better = match &best {
                None => true,
                Some((bi, bs, _)) => {
                    let be = &entries[*bi];
                    score > *bs
                        || (score == *bs
                            && match (0..e.seg_len())
                                .map(|k| seg_priority(e.seg(k)))
                                .cmp((0..be.seg_len()).map(|k| seg_priority(be.seg(k))))
                            {
                                std::cmp::Ordering::Less => true,
                                std::cmp::Ordering::Greater => false,
                                std::cmp::Ordering::Equal => e.seg_len() > be.seg_len(),
                            })
                }
            };
            if better {
                best = Some((i as usize, score, acc));
            }
        }
    }
    best.map(|(i, score, acc)| (i, acc, score))
}

/// Recursive segment matcher with backtracking over borrowed segments (the
/// allocation-free twin of [`match_entry`]). `acc` holds captured params; it is
/// fully unwound on failure, so only successful paths leave captures behind.
fn match_entry_ref<'a, 'e, E: EntryLike>(
    e: &'e E,
    pi: usize,
    ui: usize,
    url: &[&'a str],
    escaped: bool,
    acc: &mut Captures<'a>,
) -> Option<i64>
where
    'e: 'a,
{
    if pi == e.seg_len() {
        return if ui == url.len() { Some(0) } else { None };
    }
    match classify(e.seg(pi)) {
        SegKind::Static(s) => {
            if ui < url.len() && seg_is(url[ui], s, escaped) {
                match_entry_ref(e, pi + 1, ui + 1, url, escaped, acc).map(|rest| rest + 4)
            } else {
                None
            }
        }
        SegKind::Param { name, constraint } => {
            if ui < url.len() {
                let raw = url[ui];
                if escaped {
                    let decoded = percent_decode(raw);
                    if constraint_ok(constraint, &decoded) {
                        acc.push((Cow::Borrowed(name), Cow::Owned(decoded)));
                        let r = match_entry_ref(e, pi + 1, ui + 1, url, escaped, acc)
                            .map(|rest| rest + 2);
                        if r.is_none() {
                            acc.pop();
                        }
                        return r;
                    }
                } else if constraint_ok(constraint, raw) {
                    acc.push((Cow::Borrowed(name), Cow::Borrowed(raw)));
                    let r =
                        match_entry_ref(e, pi + 1, ui + 1, url, escaped, acc).map(|rest| rest + 2);
                    if r.is_none() {
                        acc.pop();
                    }
                    return r;
                }
            }
            None
        }
        SegKind::CatchAll(name) => {
            // Greedy: longest capture first. Only catch-all captures allocate
            // (the join).
            for k in (ui + 1..=url.len()).rev() {
                acc.push((
                    Cow::Borrowed(name),
                    Cow::Owned(join_range(url, ui, k, escaped)),
                ));
                if let Some(rest) = match_entry_ref(e, pi + 1, k, url, escaped, acc) {
                    return Some(rest);
                }
                acc.pop();
            }
            None
        }
        SegKind::OptionalCatchAll(name) => {
            for k in (ui..=url.len()).rev() {
                acc.push((
                    Cow::Borrowed(name),
                    Cow::Owned(join_range(url, ui, k, escaped)),
                ));
                if let Some(rest) = match_entry_ref(e, pi + 1, k, url, escaped, acc) {
                    return Some(rest + consumed_i64(ui, k));
                }
                acc.pop();
            }
            None
        }
    }
}

/// Static-segment comparison: raw equality, or (when the URL carries escapes)
/// decoded equality. Decode is the identity without escapes, so the common
/// path never allocates.
#[inline]
fn seg_is(raw: &str, static_seg: &str, escaped: bool) -> bool {
    raw == static_seg || (escaped && percent_decode(raw) == static_seg)
}

/// Join URL segments `ui..k` into a catch-all capture (always allocates, as in
/// the oracle). With escapes the pieces decode first — matching `split_path`.
fn join_range(url: &[&str], ui: usize, k: usize, escaped: bool) -> String {
    if !escaped {
        return url[ui..k].join("/");
    }
    let mut out = String::new();
    for (i, seg) in url[ui..k].iter().enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(&percent_decode(seg));
    }
    out
}

/// Best match over all entries: score (higher wins) is summed per matched URL segment
/// (static=4, param=2, optional=1, catch-all=0); ties break on per-position pattern
/// priority, then on longer patterns, then on first-in-sorted-order (deterministic).
pub(crate) fn match_in<E: EntryLike>(
    entries: &[E],
    path: &str,
) -> Option<(usize, BTreeMap<String, String>, i64)> {
    let url = split_path(path);
    let mut best: Option<BestMatch> = None;
    for (i, e) in entries.iter().enumerate() {
        if !e.matchable() {
            continue;
        }
        let mut acc: Vec<(String, String)> = Vec::new();
        if let Some(score) = match_entry(e, 0, 0, &url, &mut acc) {
            let prios: Vec<u8> = (0..e.seg_len()).map(|k| seg_priority(e.seg(k))).collect();
            let better = match &best {
                None => true,
                Some((_, b_score, b_prios, b_len, _)) => {
                    score > *b_score
                        || (score == *b_score
                            && (prios < *b_prios || (prios == *b_prios && e.seg_len() > *b_len)))
                }
            };
            if better {
                let params = acc.into_iter().collect();
                best = Some((i, score, prios, e.seg_len(), params));
            }
        }
    }
    best.map(|(i, score, _, _, params)| (i, params, score))
}

/// Recursive segment matcher with backtracking. `acc` holds captured params; it is
/// fully unwound on failure, so only successful paths leave captures behind. Score
/// accumulates on the way out, so failed branches never pollute it.
fn match_entry<E: EntryLike>(
    e: &E,
    pi: usize,
    ui: usize,
    url: &[String],
    acc: &mut Vec<(String, String)>,
) -> Option<i64> {
    if pi == e.seg_len() {
        return if ui == url.len() { Some(0) } else { None };
    }
    match classify(e.seg(pi)) {
        SegKind::Static(s) => {
            if ui < url.len() && url[ui] == s {
                match_entry(e, pi + 1, ui + 1, url, acc).map(|rest| rest + 4)
            } else {
                None
            }
        }
        SegKind::Param { name, constraint } => {
            if ui < url.len() && constraint_ok(constraint, &url[ui]) {
                acc.push((name.to_string(), url[ui].clone()));
                let r = match_entry(e, pi + 1, ui + 1, url, acc).map(|rest| rest + 2);
                if r.is_none() {
                    acc.pop();
                }
                r
            } else {
                None
            }
        }
        SegKind::CatchAll(name) => {
            // Greedy: longest capture first.
            for k in (ui + 1..=url.len()).rev() {
                acc.push((name.to_string(), url[ui..k].join("/")));
                if let Some(rest) = match_entry(e, pi + 1, k, url, acc) {
                    return Some(rest);
                }
                acc.pop();
            }
            None
        }
        SegKind::OptionalCatchAll(name) => {
            for k in (ui..=url.len()).rev() {
                acc.push((name.to_string(), url[ui..k].join("/")));
                if let Some(rest) = match_entry(e, pi + 1, k, url, acc) {
                    return Some(rest + consumed_i64(ui, k));
                }
                acc.pop();
            }
            None
        }
    }
}

/// Consumed-URL-segment count (`k - ui`, always ≥ 0 and URL-bounded) as the
/// match-score increment, without a lossy `as` cast on the hot path.
#[inline]
fn consumed_i64(ui: usize, k: usize) -> i64 {
    i64::try_from(k - ui).unwrap_or(i64::MAX)
}

/// Layout chain ids for a route, outermost first (§8.1 nesting).
///
/// Route ids encode the module directory (scanner: `routes/blog/[slug]/page`), so a
/// layout guards every route whose id lives at or under the layout's own directory:
/// layout id `routes/blog/[slug]/layout` → base `routes/blog/[slug]`; the root layout
/// `routes/layout` → base `""` (wraps everything). A layout is in the chain of route id
/// `R` iff its base is empty or `R == base + "/…"` (i.e. `R` starts with the base at a
/// path boundary, or equals it). This works identically for owned and archived
/// entries and mirrors directory containment for scanner-produced ids.
pub(crate) fn layout_chain<E: EntryLike>(entries: &[E], route_id: &str) -> Vec<RouteId> {
    let mut chain: Vec<(usize, String)> = Vec::new();
    for e in entries {
        if !matches!(e.kind(), RouteKind::Layout) {
            continue;
        }
        let id = e.id_str();
        let base = id.strip_suffix("/layout").unwrap_or("");
        let rest = route_id.strip_prefix(base);
        if base.is_empty() || rest.is_some_and(|r| r.is_empty() || r.starts_with('/')) {
            chain.push((base.len(), id.to_string()));
        }
    }
    // Outermost (shortest base) first; ties (two layouts at the same level) break on
    // id for determinism.
    chain.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    chain.into_iter().map(|(_, id)| RouteId(id)).collect()
}

/// Compile-on-demand cache for param constraint regexes (full-match semantics).
///
/// P-19: the cache is keyed by the *raw* constraint, so a hit does no
/// `format!` allocation. The anchored pattern is built only on a miss.
#[cfg(feature = "regex")]
fn regex_for(pattern: &str) -> Option<Regex> {
    static CACHE: OnceLock<RwLock<HashMap<String, Regex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    // The critical section is one plain map read/write — recover the
    // poisoned lock via `into_inner` (the house shape, the F46/F48/F51
    // repairs) instead of swallowing: a swallowed read permanently
    // misses the cache and a swallowed write silently drops every
    // compiled regex after the poisoning panic.
    //
    // The read guard lives ONLY inside this block: a same-thread
    // read→write hold self-deadlocks the std RwLock (glibc's wrlock
    // waits for its own rdlock to drain) — the first constrained-param
    // match hung every tree that carried a `:param{regex}` constraint.
    {
        let guard = cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(re) = guard.get(pattern) {
            return Some(re.clone());
        }
    }
    let full = format!("^(?:{pattern})$");
    let re = Regex::new(&full).ok()?;
    let mut guard = cache
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.insert(pattern.to_string(), re.clone());
    Some(re)
}

/// Whether a captured value satisfies a `:name{regex}` constraint. With the
/// `regex` feature off (the wasm32 edge build), a constrained param matches
/// as a superset — the edge consumes `routes.json` (never scans files) and
/// the constraint validation is the native dispatcher's job.
fn constraint_ok(constraint: Option<&str>, value: &str) -> bool {
    match constraint {
        None => true,
        #[cfg(feature = "regex")]
        Some(pattern) => regex_for(pattern).is_some_and(|re| re.is_match(value)),
        // V2-E09: no regex at the edge — accept the value (superset match).
        #[cfg(not(feature = "regex"))]
        Some(_) => {
            let _ = value;
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RouteId;

    /// Build an entry for matcher tests. The module `file` is derived from the id
    /// (mirroring the scanner: relative to the routes root) so layout-chain logic is
    /// exercised exactly as in production.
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

    fn page(id: &str, segments: &[&str]) -> RouteEntry {
        entry(id, RouteKind::Page, segments)
    }

    fn endpoint(id: &str, segments: &[&str]) -> RouteEntry {
        entry(id, RouteKind::Endpoint, segments)
    }

    fn layout(id: &str) -> RouteEntry {
        entry(id, RouteKind::Layout, &[])
    }

    fn tree(entries: Vec<RouteEntry>) -> RouteTree {
        let mut t = RouteTree::new();
        for e in entries {
            t.insert(e);
        }
        t
    }

    #[test]
    fn dispatch_index_orders_middleware_and_finds_nearest_error() {
        // P-06: outermost middleware first; nearest error boundary wins.
        let t = tree(vec![
            entry("routes/middleware", RouteKind::Middleware, &[]),
            entry("routes/blog/middleware", RouteKind::Middleware, &[]),
            entry("routes/error", RouteKind::Error, &[]),
            entry("routes/blog/error", RouteKind::Error, &[]),
            entry("routes/not-found", RouteKind::NotFound, &[]),
            page("routes/blog/page", &["blog"]),
        ]);
        let mw = t.middleware_files_for("routes/blog/page");
        let names: Vec<String> = mw.iter().map(|p| p.display().to_string()).collect();
        assert_eq!(
            names,
            vec!["routes/middleware.tsx", "routes/blog/middleware.tsx"],
            "root middleware must run before the inner one"
        );
        assert_eq!(
            t.error_route_for("routes/blog/page").as_deref(),
            Some("routes/blog/error"),
            "nearest error boundary wins"
        );
        assert_eq!(
            t.error_route_for("routes/other/page").as_deref(),
            Some("routes/error"),
        );
        assert_eq!(
            t.not_found_route().map(|(id, _)| id).as_deref(),
            Some("routes/not-found")
        );
        // A route under no inner middleware still gets only the root.
        assert_eq!(t.middleware_files_for("routes/x/page").len(), 1);
    }

    #[test]
    fn static_beats_param_beats_optional_beats_catchall() {
        let t = tree(vec![
            page("blog/:slug", &["blog", ":slug"]),
            page("*rest", &["*rest"]),
            page("*?opt", &["*?opt"]),
        ]);
        let m = t.match_path("/blog/new").unwrap();
        assert_eq!(m.route.id.0, "blog/:slug", "param beats optional catch-all");
        assert_eq!(m.score, 6, "4 for static blog + 2 for param");
        let m = t.match_path("/other").unwrap();
        assert_eq!(m.route.id.0, "*?opt", "optional catch-all beats catch-all");
        assert_eq!(m.score, 1);
        let m = t.match_path("/x/y/z").unwrap();
        assert_eq!(
            m.route.id.0, "*?opt",
            "optional catch-all keeps priority over catch-all at any depth (§8.2)"
        );
        assert_eq!(m.params.get("opt").map(String::as_str), Some("x/y/z"));
    }

    #[test]
    fn two_static_segments_beat_static_plus_param() {
        let t = tree(vec![
            page("blog/:slug", &["blog", ":slug"]),
            page("blog/new", &["blog", "new"]),
        ]);
        let m = t.match_path("/blog/new").unwrap();
        assert_eq!(
            m.route.id.0, "blog/new",
            "/blog/new must match the static route"
        );
        assert_eq!(m.score, 8);
        let m = t.match_path("/blog/other").unwrap();
        assert_eq!(m.route.id.0, "blog/:slug");
        assert_eq!(m.params.get("slug").map(String::as_str), Some("other"));
    }

    #[test]
    fn param_constraints_use_regex_full_match() {
        let t = tree(vec![page("digits/:n{\\d+}", &["digits", ":n{\\d+}"])]);
        let m = t.match_path("/digits/123").unwrap();
        assert_eq!(m.params.get("n").map(String::as_str), Some("123"));
        assert!(
            t.match_path("/digits/12a").is_none(),
            "constraint must reject non-digits"
        );
        assert!(t.match_path("/digits/x").is_none());
        assert!(t.match_path("/digits/").is_none(), "param needs a segment");
    }

    #[test]
    fn catchall_joins_multiple_segments_and_needs_one() {
        let t = tree(vec![page("docs/*rest", &["docs", "*rest"])]);
        assert!(
            t.match_path("/docs").is_none(),
            "catch-all requires >= 1 segment"
        );
        let m = t.match_path("/docs/a/b/c").unwrap();
        assert_eq!(m.params.get("rest").map(String::as_str), Some("a/b/c"));
        assert_eq!(m.score, 4, "static docs contributes 4, catch-all 0");
    }

    #[test]
    fn optional_catchall_matches_zero_or_more() {
        let t = tree(vec![page("*?path", &["*?path"])]);
        let m = t.match_path("/").unwrap();
        assert_eq!(m.params.get("path").map(String::as_str), Some(""));
        assert_eq!(m.score, 0, "zero consumed segments score 0");
        let m = t.match_path("/a/b").unwrap();
        assert_eq!(m.params.get("path").map(String::as_str), Some("a/b"));
        assert_eq!(m.score, 2, "1 per consumed segment");
    }

    #[test]
    fn trailing_slash_query_and_double_slashes_are_tolerated() {
        let t = tree(vec![page("blog/:slug", &["blog", ":slug"])]);
        let plain = t.match_path("/blog/x");
        let trailing = t.match_path("/blog/x/");
        let query = t.match_path("/blog/x?utm=1");
        let doubled = t.match_path("//blog//x");
        assert_eq!(plain, trailing);
        assert_eq!(plain, query);
        assert_eq!(plain, doubled);
        assert!(plain.is_some());
    }

    #[test]
    fn params_are_percent_decoded() {
        let t = tree(vec![
            page("blog/:slug", &["blog", ":slug"]),
            page("my dir", &["my dir"]),
        ]);
        let m = t.match_path("/blog/hello%20world").unwrap();
        assert_eq!(
            m.params.get("slug").map(String::as_str),
            Some("hello world")
        );
        let m = t.match_path("/blog/a%2Fb").unwrap();
        assert_eq!(
            m.params.get("slug").map(String::as_str),
            Some("a/b"),
            "%2F decodes inside params"
        );
        assert!(
            t.match_path("/my%20dir").is_some(),
            "decoded static segments match"
        );
    }

    #[test]
    fn i18n_prefixed_static_route_wins_over_param_fallback() {
        let t = tree(vec![
            page("blog", &["blog"]),
            page("en/blog", &["en", "blog"]),
            page(":locale/about", &[":locale", "about"]),
        ]);
        // §16.4: /en/blog exists both with and without prefix; the prefixed exact
        // (static) match wins over treating `en` as a `[locale]` param.
        let m = t.match_path("/en/blog").unwrap();
        assert_eq!(m.route.id.0, "en/blog");
        let m = t.match_path("/en/about").unwrap();
        assert_eq!(m.route.id.0, ":locale/about");
        assert_eq!(m.params.get("locale").map(String::as_str), Some("en"));
        let m = t.match_path("/blog").unwrap();
        assert_eq!(m.route.id.0, "blog");
    }

    #[test]
    fn root_matches_and_unknown_is_none() {
        let t = tree(vec![page("page", &[])]);
        assert!(t.match_path("/").is_some());
        assert!(t.match_path("").is_some(), "empty path is the root");
        assert!(t.match_path("/nope").is_none());
        assert!(t.match_path("/a/b").is_none());
    }

    #[test]
    fn endpoints_match_but_slots_and_boundaries_do_not() {
        let mut t = tree(vec![
            endpoint("api/users", &["api", "users"]),
            layout("layout"),
        ]);
        let mut slot_page = page("@modal/page", &[]);
        slot_page.slot = Some("@modal".to_string());
        t.insert(slot_page);
        let m = t.match_path("/api/users").unwrap();
        assert_eq!(m.route.id.0, "api/users");
        assert!(
            t.match_path("/layout").is_none(),
            "layouts are not match targets"
        );
        assert!(
            t.match_path("/@modal/page").is_none(),
            "slot pages are not URL-addressable"
        );
    }

    #[test]
    fn layout_chain_runs_root_to_leaf() {
        let t = tree(vec![
            layout("layout"),
            layout("blog/layout"),
            layout("blog/[slug]/layout"),
            page("blog/[slug]", &["blog", ":slug"]),
        ]);
        let m = t.match_path("/blog/x").unwrap();
        let ids: Vec<&str> = m.layout_chain.iter().map(|i| i.0.as_str()).collect();
        assert_eq!(ids, vec!["layout", "blog/layout", "blog/[slug]/layout"]);
        // A page without nearby layouts still gets the outer chain.
        let t2 = tree(vec![layout("layout"), page("page", &[])]);
        let m2 = t2.match_path("/").unwrap();
        assert_eq!(m2.layout_chain, vec![RouteId("layout".to_string())]);
    }

    #[test]
    fn matcher_never_panics_on_degenerate_inputs() {
        let t = tree(vec![
            page("*rest", &["*rest"]),
            page("*?opt", &["*?opt"]),
            page(":a/:b", &[":a", ":b"]),
            page("a/*rest", &["a", "*rest"]),
        ]);
        for path in ["", "/", "///", "/%", "%", "/a/b/c/d/e", "/a%2Fb/%20"] {
            let _ = t.match_path(path);
        }
    }

    #[test]
    fn table_rows_are_sorted_triples() {
        let mut t = tree(vec![
            page("blog/:slug", &["blog", ":slug"]),
            endpoint("api/users", &["api", "users"]),
            layout("layout"),
        ]);
        t.entries[0].tags = vec!["t1".to_string()];
        let rows = t.table();
        assert_eq!(
            rows,
            vec![
                ("/".to_string(), "layout".to_string(), vec![]),
                ("/api/users".to_string(), "endpoint".to_string(), vec![]),
                (
                    "/blog/:slug".to_string(),
                    "page".to_string(),
                    vec!["t1".to_string()]
                ),
            ]
        );
    }
}
