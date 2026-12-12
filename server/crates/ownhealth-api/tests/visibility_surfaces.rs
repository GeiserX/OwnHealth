//! Every HTTP route the server registers has a declared visibility policy
//! (`ownhealth_core::visibility::surfaces`). The routes are read from the router sources of every
//! crate that registers one: each `.route(path, ...)` method binding and each `.route_service`.

use std::collections::BTreeSet;
use std::path::Path;

use ownhealth_core::visibility::surfaces::{self, Policy, Surface, Transport};

const ROUTER_CRATES: [&str; 3] = ["ownhealth-api/src", "ownhealth-mcp/src", "ownhealth/src"];

/// Every `METHOD path` one Rust source registers.
fn routes_in(source: &str) -> BTreeSet<String> {
    let start = regex::Regex::new(r#"\.route(_service)?\(\s*"([^"]+)"\s*,"#).expect("route pattern");
    let method = regex::Regex::new(r"(?:^|[^A-Za-z0-9_])(get|post|put|delete|patch|any|head|options)\s*\(")
        .expect("method pattern");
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
        for mm in method.captures_iter(&rest[..end]) {
            out.insert(format!("{} {path}", mm[1].to_uppercase()));
        }
    }
    out
}

fn routes_under(dir: &Path, found: &mut BTreeSet<String>) {
    for entry in dir.read_dir().expect("router source directory") {
        let path = entry.expect("router source entry").path();
        if path.is_dir() {
            routes_under(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.extend(routes_in(&std::fs::read_to_string(&path).expect("router source")));
        }
    }
}

fn served() -> BTreeSet<String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = BTreeSet::new();
    for c in ROUTER_CRATES {
        routes_under(&crates.join(c), &mut found);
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
    assert_eq!(routes_in(src), want);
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
