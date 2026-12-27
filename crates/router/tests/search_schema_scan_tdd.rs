//! V2-E02 tail: the scanned `has_search_schema` route flag (spec
//! `docs/spec-v0.2-draft.md` §V2-E02 + base-spec §10.1 "search params not
//! declared as cache keys").
//!
//! The scanner is the ONE source-of-truth scan: `route_entry_for` computes
//! the flag off the page's own `page.server.ts` (the same read the
//! `needs_parent` verdict uses), the manifest row reports it, the archive
//! carries it for the mmap tree, and the `MatchedView` accessor reads both
//! trees in place — the dispatch route stage folds the declared search
//! dimension into the §11 L0 key from that one flag.

use oxide_fw_router::{ArchivedTree, MatchedView, RouteEntry, RouteId, RouteKind, RouteTree};

/// Write a minimal routes tree under a temp root: one page (plus its
/// optional `page.server.ts` content) and one layout.
fn scan_fixture(page_server_src: Option<&str>) -> (tempfile::TempDir, RouteTree) {
    let dir = tempfile::tempdir().unwrap();
    let routes = dir.path().join("routes");
    std::fs::create_dir_all(&routes).unwrap();
    std::fs::write(routes.join("page.tsx"), "export default () => null;\n").unwrap();
    if let Some(src) = page_server_src {
        std::fs::write(routes.join("page.server.ts"), src).unwrap();
    }
    std::fs::create_dir_all(routes.join("blog")).unwrap();
    std::fs::write(routes.join("blog/page.tsx"), "export default () => null;\n").unwrap();
    if let Some(src) = page_server_src {
        std::fs::write(routes.join("blog/page.server.ts"), src).unwrap();
    }
    let tree = RouteTree::scan(&routes).unwrap();
    (dir, tree)
}

const DECLARED: &str = "export const searchSchema = { q: null };\n\
                        export async function load({ searchParams }) {\n\
                        \x20 return { q: searchParams.get('q') };\n\
                        }\n";
const UNDECLARED: &str = "export async function load({ params }) {\n\
                          \x20 return { slug: params.slug };\n\
                          }\n";

#[test]
fn e02_a_declared_schema_marks_the_page_route() {
    let (_d, tree) = scan_fixture(Some(DECLARED));
    let page = tree
        .entries
        .iter()
        .find(|e| e.id.0 == "routes/page")
        .expect("the page entry scanned");
    assert!(
        page.has_search_schema,
        "the declaring page.server.ts marks the route"
    );
    let layout_like = tree
        .entries
        .iter()
        .find(|e| e.id.0 == "routes/blog/page")
        .expect("the nested page entry scanned");
    assert!(
        layout_like.has_search_schema,
        "every page module is scanned by the same rule"
    );
}

#[test]
fn e02_a_schema_less_server_module_never_marks_the_route() {
    let (_d, tree) = scan_fixture(Some(UNDECLARED));
    assert!(
        tree.entries.iter().all(|e| !e.has_search_schema),
        "a loader without the declaration stays unmarked"
    );
}

#[test]
fn e02_a_page_without_a_server_module_is_unmarked() {
    let (_d, tree) = scan_fixture(None);
    assert!(
        tree.entries.iter().all(|e| !e.has_search_schema),
        "no page.server.ts, no declaration"
    );
}

#[test]
fn e02_the_flag_rides_the_archive_and_the_view_reads_both_trees() {
    let (_d, mut tree) = scan_fixture(Some(DECLARED));
    // One page opts in declaratively, the other stays plain — the view
    // must answer per route, not per tree.
    let plain = tree
        .entries
        .iter_mut()
        .find(|e| e.id.0 == "routes/blog/page")
        .unwrap();
    plain.has_search_schema = false;

    let live_view = MatchedView::live(&tree, "/").unwrap();
    assert!(live_view.has_search_schema(), "the live arm reads the flag");
    assert!(
        !MatchedView::live(&tree, "/blog")
            .unwrap()
            .has_search_schema(),
        "the plain page stays unmarked in the live arm"
    );

    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("routes.manifest");
    tree.archive_to(&archive).unwrap();
    let archived = ArchivedTree::load_archived(&archive).unwrap();
    assert!(
        MatchedView::archived(&archived, "/")
            .unwrap()
            .has_search_schema(),
        "the archived arm reads the flag in place"
    );
    assert!(
        !MatchedView::archived(&archived, "/blog")
            .unwrap()
            .has_search_schema(),
        "the archived plain page stays unmarked"
    );
}

#[test]
fn e02_serde_defaults_keep_the_old_manifest_shape_decodable() {
    // The manifest JSON round trip: a pre-E02 manifest row (no
    // `hasSearchSchema` key) still decodes — `#[serde(default)]` keeps the
    // additive-field contract the `live`/`priority` rows set.
    let row: RouteEntry = serde_json::from_str(
        r#"{
            "id": "routes/page",
            "kind": "Page",
            "segments": [],
            "file": "page.tsx",
            "render_mode": null,
            "tags": [],
            "has_server_module": false,
            "needs_parent": false,
            "slot": null
        }"#,
    )
    .expect("a pre-E02 manifest row decodes");
    assert!(!row.has_search_schema, "absent decodes false");
    let row: RouteEntry = serde_json::from_str(
        r#"{
            "id": "routes/page",
            "kind": "Page",
            "segments": [],
            "file": "page.tsx",
            "render_mode": null,
            "tags": [],
            "has_server_module": true,
            "needs_parent": false,
            "slot": null,
            "hasSearchSchema": true
        }"#,
    )
    .expect("a manifest row with the camelCase flag decodes");
    assert!(row.has_search_schema);
}

#[test]
fn e02_insert_built_entries_carry_the_flag_to_the_view() {
    // `RouteTree::insert` (the plugins' §15.2 route hook) builds entries
    // without a scan — the flag is a plain field, so a plugin-inserted
    // declaring entry rides the same view accessor.
    let mut tree = RouteTree::new();
    tree.insert(RouteEntry {
        id: RouteId("routes/plugin/page".into()),
        kind: RouteKind::Page,
        segments: vec!["plugin".into()],
        file: "plugin/page.tsx".into(),
        render_mode: None,
        tags: Vec::new(),
        has_server_module: true,
        slot: None,
        needs_parent: false,
        live: None,
        priority: None,
        has_search_schema: true,
    });
    assert!(
        MatchedView::live(&tree, "/plugin")
            .unwrap()
            .has_search_schema(),
        "an inserted declaring entry answers through the view"
    );
}
