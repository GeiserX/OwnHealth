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

/// The one router that builds its paths at run time: `routes/health_log.rs` registers the same
/// routes for every health log kind in `ownhealth_core::health_log::KINDS`, under
/// `/profiles/{p}/<kind path>`. Each entry is the path expression of one `.route(` call there, the
/// suffix it adds to the kind's path and the methods it binds. The scan reads the methods from the
/// source and fails on any other non-literal path, in that file or any other.
const GENERATED_FILE: &str = "ownhealth-api/src/routes/health_log.rs";
const GENERATED: [(&str, &str, &[&str]); 4] = [
    ("&base,", "", &["GET", "POST"]),
    ("&format!(\"{base}/{{log_id}}\"),", "/{log_id}", &["GET"]),
    (
        "&format!(\"{base}/{{log_id}}/correct\"),",
        "/{log_id}/correct",
        &["POST"],
    ),
    (
        "&format!(\"{base}/{{log_id}}/retract\"),",
        "/{log_id}/retract",
        &["POST"],
    ),
];

/// The arguments of a call whose opening parenthesis ends just before `rest`, up to its closing one.
fn call_args(rest: &str) -> &str {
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
    &rest[..end]
}

fn method_pattern() -> regex::Regex {
    regex::Regex::new(r"(?:^|[^A-Za-z0-9_])(get|post|put|delete|patch|any|head|options)\s*\(").expect("method pattern")
}

/// The health log routes, one set per kind. Panics unless every `.route(` call in the generated
/// router matches one `GENERATED` entry, path expression and methods, and every entry is used once.
fn generated_routes(file: &str, source: &str) -> BTreeSet<String> {
    let method = method_pattern();
    let any_route = regex::Regex::new(r"\.route(_service)?\(").expect("any route pattern");
    let unscanned = regex::Regex::new(r"\.(nest|nest_service|fallback|fallback_service)\(").expect("unscanned pattern");
    if let Some(m) = unscanned.find(source) {
        panic!("{file}: {} hides its routes from the visibility scan", m.as_str());
    }
    let mut used = [false; GENERATED.len()];
    for m in any_route.find_iter(source) {
        let args = call_args(&source[m.end()..]);
        let expr = args.trim_start();
        let i = GENERATED
            .iter()
            .position(|(e, _, _)| expr.starts_with(e))
            .unwrap_or_else(|| {
                panic!(
                    "{file}: a {} call the visibility scan does not know; add it to GENERATED",
                    m.as_str()
                )
            });
        assert!(!used[i], "{file}: two .route calls with the path {}", GENERATED[i].0);
        used[i] = true;
        let bound: BTreeSet<String> = method.captures_iter(args).map(|c| c[1].to_uppercase()).collect();
        let want: BTreeSet<String> = GENERATED[i].2.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            bound, want,
            "{file}: the methods of .route({}) changed; update GENERATED",
            GENERATED[i].0
        );
    }
    assert!(
        used.iter().all(|u| *u),
        "{file}: a GENERATED route is no longer registered"
    );
    let mut out = BTreeSet::new();
    for spec in ownhealth_core::health_log::KINDS {
        for (_, suffix, methods) in GENERATED {
            for m in methods {
                out.insert(format!("{m} /profiles/{{p}}/{}{suffix}", spec.path));
            }
        }
    }
    out
}

/// Every `METHOD path` one Rust source registers. Panics on a `.route` whose path is not a string
/// literal or that binds no method the scan recognises, and on an unknown `.nest`, `.nest_service`,
/// `.fallback` or `.fallback_service`: a router the scan cannot read must not pass as covered.
fn routes_in(file: &str, source: &str) -> BTreeSet<String> {
    if file.ends_with(GENERATED_FILE) {
        return generated_routes(file, source);
    }
    let start = regex::Regex::new(r#"\.route(_service)?\(\s*"([^"]+)"\s*,"#).expect("route pattern");
    let any_route = regex::Regex::new(r"\.route(_service)?\(").expect("any route pattern");
    let unscanned = regex::Regex::new(r"\.(nest|nest_service|fallback|fallback_service)\(").expect("unscanned pattern");
    let method = method_pattern();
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
        let args = call_args(&source[m.get(0).expect("whole match").end()..]);
        let before = out.len();
        for mm in method.captures_iter(args) {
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
        // a path built at run time passes only in the health log router
        r#"Router::new().route(&base, get(one).post(add))"#,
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

#[test]
fn the_health_log_router_is_read_from_its_source_and_kinds() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/routes/health_log.rs");
    let name = file.display().to_string();
    let source = std::fs::read_to_string(&file).expect("health log router");
    let found = routes_in(&name, &source);
    for spec in ownhealth_core::health_log::KINDS {
        let base = format!("/profiles/{{p}}/{}", spec.path);
        for want in [
            format!("GET {base}"),
            format!("POST {base}"),
            format!("GET {base}/{{log_id}}"),
            format!("POST {base}/{{log_id}}/correct"),
            format!("POST {base}/{{log_id}}/retract"),
        ] {
            assert!(found.contains(&want), "{want} missing from {found:?}");
        }
    }
    assert_eq!(found.len(), 5 * ownhealth_core::health_log::KINDS.len());
    // a route the exception does not know, a changed method or a dropped route fails the scan
    let extra = source.replacen(
        "            .route(\n                &base,",
        "            .route(&format!(\"{base}/export\"), get(export))\n            .route(\n                &base,",
        1,
    );
    let changed = source.replacen(
        "            .route(\n                &format!(\"{base}/{{log_id}}/retract\"),\n                post(",
        "            .route(\n                &format!(\"{base}/{{log_id}}/retract\"),\n                delete(",
        1,
    );
    let dropped = source.replacen(
        "&format!(\"{base}/{{log_id}}/correct\"),",
        "&format!(\"{base}/{{log_id}}\"),",
        1,
    );
    let nested = format!("{source}\nfn x() {{ Router::new().nest(\"/v2\", router()); }}");
    for broken in [extra, changed, dropped, nested] {
        assert_ne!(broken, source, "the planted change did not apply");
        let caught = std::panic::catch_unwind(|| routes_in(&name, &broken));
        assert!(caught.is_err(), "the scan accepted a changed health log router");
    }
}
