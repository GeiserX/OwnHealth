//! Every HTTP route the server registers has a declared visibility policy
//! (`ownhealth_core::visibility::surfaces`). The routes are read from the router sources of every
//! crate that registers one: each `.route(path, ...)` method binding and each `.route_service`.

use std::collections::BTreeSet;
use std::path::Path;

use ownhealth_core::visibility::surfaces::{self, Policy, Surface, Transport};

const ROUTER_CRATES: [&str; 3] = ["ownhealth-api/src", "ownhealth-mcp/src", "ownhealth/src"];

/// The router calls the scan cannot read a path from: each known one, by file and the text that
/// follows the call. Any other is a route the scan would miss, so it fails the test.
const KNOWN_UNSCANNED: [(&str, &str); 3] = [
    // the REST routers mounted under /api (their paths are written without the prefix)
    ("ownhealth/src/app.rs", ".nest(\n            \"/api\","),
    // the web UI's static files: no profile data
    ("ownhealth/src/app.rs", ".fallback(move |uri: Uri|"),
    // a unit test of the device routes
    (
        "ownhealth-api/src/routes/devices.rs",
        ".nest(\"/api\", crate::router())",
    ),
];

/// Every `METHOD path` one Rust source registers. Panics on a `.route` whose path is not a string
/// literal or that binds no method the scan recognises, and on an unknown `.nest`, `.nest_service`,
/// `.fallback` or `.fallback_service`: a router the scan cannot read must not pass as covered.
fn routes_in(file: &str, source: &str) -> BTreeSet<String> {
    let start = regex::Regex::new(r#"\.route(_service)?\(\s*"([^"]+)"\s*,"#).expect("route pattern");
    let any_route = regex::Regex::new(r"\.route(_service)?\(").expect("any route pattern");
    let unscanned = regex::Regex::new(r"\.(nest|nest_service|fallback|fallback_service)\(").expect("unscanned pattern");
    let method = regex::Regex::new(r"(?:^|[^A-Za-z0-9_])(get|post|put|delete|patch|any|head|options)\s*\(")
        .expect("method pattern");
    let literal: BTreeSet<usize> = start.find_iter(source).map(|m| m.start()).collect();
    for m in any_route.find_iter(source) {
        assert!(
            literal.contains(&m.start()),
            "{file}: a {} call without a string-literal path; the visibility scan cannot read it",
            m.as_str()
        );
    }
    for m in unscanned.find_iter(source) {
        let known = KNOWN_UNSCANNED
            .iter()
            .any(|(f, text)| file.ends_with(f) && source[m.start()..].starts_with(text));
        assert!(
            known,
            "{file}: {} hides its routes from the visibility scan; register them with .route or add the call to KNOWN_UNSCANNED with its policy",
            m.as_str()
        );
    }
    let mut out = BTreeSet::new();
    for m in start.captures_iter(source) {
        let path = &m[2];
        if m.get(1).is_some() {
            out.insert(format!("ANY {path}"));
            continue;
        }
        // the arguments of this .route( call, up to its closing parenthesis
        let rest = &source[m.get(0).expect("whole match").end()..];
        let mut depth = 1;
        let end = rest
            .char_indices()
            .find(|(_, c)| {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                depth == 0
            })
            .map_or(rest.len(), |(i, _)| i);
        let before = out.len();
        for mm in method.captures_iter(&rest[..end]) {
            out.insert(format!("{} {path}", mm[1].to_uppercase()));
        }
        assert!(
            out.len() > before,
            "{file}: .route(\"{path}\", ...) binds no method the visibility scan recognises"
        );
    }
    out
}

fn routes_under(dir: &Path, found: &mut BTreeSet<String>) {
    for entry in dir.read_dir().expect("router source directory") {
        let path = entry.expect("router source entry").path();
        if path.is_dir() {
            routes_under(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let file = path.display().to_string();
            found.extend(routes_in(
                &file,
                &std::fs::read_to_string(&path).expect("router source"),
            ));
        }
    }
}

fn served() -> BTreeSet<String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = BTreeSet::new();
    let mut seen_in: Vec<BTreeSet<String>> = Vec::new();
    for c in ROUTER_CRATES {
        let mut mine = BTreeSet::new();
        routes_under(&crates.join(c), &mut mine);
        found.extend(mine.iter().cloned());
        seen_in.push(mine);
    }
    // ownhealth-api's paths are mounted under /api and written without the prefix, so a surface id
    // names its route only while no path is served both under /api and at the root
    let api = &seen_in[0];
    for other in &seen_in[1..] {
        let both: Vec<&String> = api.intersection(other).collect();
        assert!(
            both.is_empty(),
            "routes served both under /api and at the root share a surface id: {both:?}"
        );
    }
    found
}

#[test]
fn every_http_route_has_a_declared_visibility_policy() {
    let found = served();
    // the census of December 2026: 222 REST bindings and 8 outside /api
    assert!(found.len() >= 230, "found only {} routes: the scan broke", found.len());
    if let Err(problems) = surfaces::audit(Transport::Http, found) {
        panic!("visibility policy registry is out of date:\n{}", problems.join("\n"));
    }
}

#[test]
fn the_route_scan_sees_methods_services_and_chains() {
    let src = r#"
        Router::new()
            .route("/a/{id}", get(one).post(add))
            .route(
                "/b",
                axum::routing::any(proxy),
            )
            .route_service("/svc", service)
            .route("/c", get(feed).head(no_head))
    "#;
    let want: BTreeSet<String> = ["GET /a/{id}", "POST /a/{id}", "ANY /b", "ANY /svc", "GET /c", "HEAD /c"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(routes_in("example.rs", src), want);
}

#[test]
fn a_router_the_scan_cannot_read_fails_the_scan() {
    for src in [
        r#"Router::new().route(PATH, get(one))"#,
        r#"Router::new().route("/x", handlers)"#,
        r#"Router::new().nest("/v2", other())"#,
        r#"Router::new().nest_service("/files", ServeDir::new("x"))"#,
        r#"Router::new().fallback(handler)"#,
    ] {
        let caught = std::panic::catch_unwind(|| routes_in("example.rs", src));
        assert!(caught.is_err(), "the scan accepted {src}");
    }
}

#[test]
fn a_new_route_without_a_policy_fails_the_check() {
    let mut found = served();
    found.insert("GET /profiles/{p}/brand-new".into());
    let problems = surfaces::audit(Transport::Http, found).expect_err("an undeclared route must fail");
    assert!(
        problems
            .iter()
            .any(|p| p.starts_with("GET /profiles/{p}/brand-new: no declared"))
    );
    // and a declared one that is gone fails too
    let declared = [Surface {
        id: "GET /gone",
        policy: Policy::NoProfileData,
    }];
    assert!(surfaces::audit_against(Transport::Http, served(), &declared, surfaces::UNCONVERTED).is_err());
}
