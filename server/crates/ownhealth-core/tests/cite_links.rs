//! scripts/cite-links.sh checks the links of the connector pages (docs/connectors) as well as the cited
//! data files. These tests run the script itself, with no network: `--list` prints the links a run would
//! fetch, and a page whose link a fake `curl` answers as a host that does not resolve must make a run
//! fail.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// Run the script. `bin`, when given, goes first on its PATH, so a fake `curl` there answers instead of
/// the real one.
fn run(args: &[&str], bin: Option<&Path>) -> Output {
    run_in(None, args, bin)
}

/// Run the script from the directory `cwd`, when given, so a relative directory argument resolves there.
fn run_in(cwd: Option<&Path>, args: &[&str], bin: Option<&Path>) -> Output {
    let mut cmd = Command::new("bash");
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    if let Some(bin) = bin {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![bin.to_path_buf()];
        dirs.extend(std::env::split_paths(&path));
        cmd.env("PATH", std::env::join_paths(dirs).expect("PATH"));
    }
    cmd.arg(repo().join("scripts/cite-links.sh"))
        .args(args)
        .output()
        .expect("bash runs scripts/cite-links.sh")
}

/// The https links of one text, read left to right using the script's delimiters.
/// A bracketed host keeps its closing bracket. A trailing period or parenthesis is removed.
fn links(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("https://") {
        let tail = &rest[i..];
        let delimiter = |c: char| c.is_whitespace() || "\"'`,]}<>|".contains(c);
        let head = tail
            .strip_prefix("https://[")
            .and_then(|host| {
                let end = host.find(|c| c == '[' || delimiter(c))?;
                (end > 0 && host.as_bytes()[end] == b']').then_some("https://[".len() + end + 1)
            })
            .unwrap_or(0);
        let end = tail[head..].find(delimiter).map_or(tail.len(), |i| head + i);
        out.push(tail[..end].trim_end_matches(['.', ')']).to_string());
        rest = &tail[end..];
    }
    out
}

/// The links of every page under docs/connectors.
fn page_links() -> Vec<String> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(repo().join("docs/connectors")).expect("docs/connectors") {
        let path = e.expect("entry").path();
        if path.extension().is_some_and(|x| x == "md") {
            out.extend(links(&std::fs::read_to_string(&path).expect("page")));
        }
    }
    out.sort();
    out.dedup();
    out
}

#[test]
fn the_link_reader_stops_where_the_script_stops() {
    let text = "See <https://a.example/x>, [b](https://b.example/y). `https://c.example/z` \
                https://web.archive.org/web/1/https://d.example/w.pdf\n\
                servers: [https://x.example/fhir, https://y.example/fhir]\n";
    assert_eq!(
        links(text),
        [
            "https://a.example/x",
            "https://b.example/y",
            "https://c.example/z",
            "https://web.archive.org/web/1/https://d.example/w.pdf",
            "https://x.example/fhir",
            "https://y.example/fhir"
        ]
    );
}

#[test]
fn a_default_run_checks_every_link_of_the_connector_pages() {
    let out = run(&["--list"], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let listed = String::from_utf8_lossy(&out.stdout);
    let listed: Vec<&str> = listed.lines().collect();
    let pages = page_links();
    // 14 vendor pages, each with at least one source
    assert!(pages.len() >= 14, "every connector page cites its source: {pages:?}");
    for url in &pages {
        assert!(listed.contains(&url.as_str()), "{url} is not checked");
    }
    // the cited data files stay in the run
    assert!(listed.contains(&"https://pubmed.ncbi.nlm.nih.gov/34120177/"));
    assert!(listed.len() > pages.len() + 100, "{} links", listed.len());
}

#[test]
fn a_dead_link_in_a_connector_page_fails_the_run() {
    let tree = tempfile::tempdir().expect("tempdir");
    let dir = tree.path().join("docs/connectors");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(
        dir.join("acme.md"),
        "# Acme\n\n> The vendor's words.\n\nSource: <https://terms.cite-links-test.invalid/api>\nFetched: 2026-11-25\n",
    )
    .expect("page");
    // A fake curl answers as curl does for a host that does not resolve (exit 6), and writes down the
    // link it was given, so the test asks no resolver and reaches no network.
    let bin = tree.path().join("bin");
    let asked = tree.path().join("asked");
    std::fs::create_dir_all(&bin).expect("mkdir bin");
    std::fs::write(
        bin.join("curl"),
        format!(
            "#!/bin/sh\nfor a; do last=$a; done\nprintf '%s\\n' \"$last\" >>'{}'\nexit 6\n",
            asked.display()
        ),
    )
    .expect("fake curl");
    std::fs::set_permissions(bin.join("curl"), std::fs::Permissions::from_mode(0o755)).expect("chmod fake curl");
    let out = run(&[dir.to_str().expect("utf-8 path")], Some(&bin));
    assert_eq!(
        std::fs::read_to_string(&asked).unwrap_or_default(),
        "https://terms.cite-links-test.invalid/api\n",
        "the fake curl, not a real one, was asked for the link"
    );
    let report = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{report}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        report.contains("1 links under") && report.contains("1 dead"),
        "{report}"
    );
    assert!(
        report.contains("| https://terms.cite-links-test.invalid/api |"),
        "{report}"
    );
    assert!(report.contains("acme.md |"), "{report}");
}

/// Write an executable fake `curl` into `bin`.
fn fake_curl(bin: &Path, script: &str) {
    std::fs::create_dir_all(bin).expect("mkdir bin");
    std::fs::write(bin.join("curl"), script).expect("fake curl");
    std::fs::set_permissions(bin.join("curl"), std::fs::Permissions::from_mode(0o755)).expect("chmod fake curl");
}

#[test]
fn a_link_in_a_yaml_flow_list_stops_before_the_closing_bracket() {
    let tree = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tree.path().join("list.yaml"),
        "a:\n  servers: [https://one.example/fhir/r4]\nb:\n  servers: [https://two.example/fhir, https://three.example/fhir]\n",
    )
    .expect("yaml");
    let out = run(&["--list", tree.path().to_str().expect("utf-8 path")], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let listed = String::from_utf8_lossy(&out.stdout);
    let listed: Vec<&str> = listed.lines().collect();
    assert_eq!(
        listed,
        [
            "https://one.example/fhir/r4",
            "https://three.example/fhir",
            "https://two.example/fhir"
        ]
    );
    assert!(listed.iter().all(|u| !u.ends_with(']')), "{listed:?}");
}

#[test]
fn a_fhir_base_is_checked_at_its_metadata() {
    let tree = tempfile::tempdir().expect("tempdir");
    let dir = tree.path().join("data");
    std::fs::create_dir_all(dir.join("connectors")).expect("mkdir");
    std::fs::write(
        dir.join("connectors/connectors.yaml"),
        "acme:\n  servers: [https://fhir.cite-links-test.invalid/v3/fhir]\n",
    )
    .expect("connectors");
    // The fake curl answers 404 at the base and 200 at base/metadata, as a FHIR server can, and
    // writes down every link it was asked for.
    let bin = tree.path().join("bin");
    let asked = tree.path().join("asked");
    fake_curl(
        &bin,
        &format!(
            "#!/bin/sh\nfor a; do last=$a; done\nprintf '%s\\n' \"$last\" >>'{}'\n\
             case $last in */metadata) printf '200 %s' \"$last\" ;; *) printf '404 %s' \"$last\" ;; esac\n",
            asked.display()
        ),
    );
    let out = run(&[dir.to_str().expect("utf-8 path")], Some(&bin));
    let report = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        std::fs::read_to_string(&asked).unwrap_or_default(),
        "https://fhir.cite-links-test.invalid/v3/fhir/metadata\n",
        "the base is fetched at its metadata"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{report}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        report.contains("1 links under") && report.contains("0 dead"),
        "{report}"
    );
}

#[test]
fn a_dead_fhir_base_is_reported_under_its_base_address() {
    let tree = tempfile::tempdir().expect("tempdir");
    let dir = tree.path().join("data");
    std::fs::create_dir_all(dir.join("connectors")).expect("mkdir");
    std::fs::write(
        dir.join("connectors/connectors.yaml"),
        "acme:\n  servers: [https://fhir.cite-links-test.invalid/r4/]\n",
    )
    .expect("connectors");
    // The base answers 200 and its metadata 404: the server is gone even though the base address
    // still answers, so the run must fail on the metadata answer.
    let bin = tree.path().join("bin");
    fake_curl(
        &bin,
        "#!/bin/sh\nfor a; do last=$a; done\n\
         case $last in */metadata) printf '404 %s' \"$last\" ;; *) printf '200 %s' \"$last\" ;; esac\n",
    );
    let out = run(&[dir.to_str().expect("utf-8 path")], Some(&bin));
    let report = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert!(
        report.contains("| https://fhir.cite-links-test.invalid/r4/ | 404 |"),
        "{report}"
    );
    assert!(!report.contains("/metadata"), "{report}");
}

/// A fake `curl` that answers 200 at a FHIR base's metadata and at the registration page of the
/// fixtures below, 404 anywhere else, and writes down every link it was asked for into `asked`.
fn fhir_curl(bin: &Path, asked: &Path) {
    fake_curl(
        bin,
        &format!(
            "#!/bin/sh\nfor a; do last=$a; done\nprintf '%s\\n' \"$last\" >>'{}'\n\
             case $last in */metadata | https://reg.*) printf '200 %s' \"$last\" ;; *) printf '404 %s' \"$last\" ;; esac\n",
            asked.display()
        ),
    );
}

#[test]
fn a_fhir_base_in_a_yaml_block_list_is_checked_at_its_metadata() {
    let tree = tempfile::tempdir().expect("tempdir");
    let dir = tree.path().join("data");
    std::fs::create_dir_all(dir.join("connectors")).expect("mkdir");
    std::fs::write(
        dir.join("connectors/connectors.yaml"),
        "connectors:\n  - id: acme\n    servers:\n      # production\n      - https://fhir.cite-links-test.invalid/v3/fhir\n\n      - https://sandbox.cite-links-test.invalid/v3/fhir\n    registration: https://reg.cite-links-test.invalid/\n",
    )
    .expect("connectors");
    let bin = tree.path().join("bin");
    let asked = tree.path().join("asked");
    fhir_curl(&bin, &asked);
    let out = run(&[dir.to_str().expect("utf-8 path")], Some(&bin));
    let report = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        std::fs::read_to_string(&asked).unwrap_or_default(),
        "https://fhir.cite-links-test.invalid/v3/fhir/metadata\n\
         https://reg.cite-links-test.invalid/\n\
         https://sandbox.cite-links-test.invalid/v3/fhir/metadata\n",
        "the list items are fetched at their metadata, the line after the list at its address"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{report}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_fhir_base_is_found_under_a_relative_directory() {
    let tree = tempfile::tempdir().expect("tempdir");
    let dir = tree.path().join("data");
    std::fs::create_dir_all(dir.join("connectors")).expect("mkdir");
    std::fs::write(
        dir.join("connectors/connectors.yaml"),
        "acme:\n  servers: [https://fhir.cite-links-test.invalid/v3/fhir]\n",
    )
    .expect("connectors");
    let bin = tree.path().join("bin");
    let asked = tree.path().join("asked");
    fhir_curl(&bin, &asked);
    let out = run_in(Some(&dir), &["connectors"], Some(&bin));
    let report = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        std::fs::read_to_string(&asked).unwrap_or_default(),
        "https://fhir.cite-links-test.invalid/v3/fhir/metadata\n",
        "the base is fetched at its metadata"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{report}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn fhir_bases_in_a_multiline_flow_list_are_checked_at_their_metadata() {
    let tree = tempfile::tempdir().expect("tempdir");
    let dir = tree.path();
    std::fs::write(
        dir.join("connectors.yaml"),
        "acme:\n  servers: [\n    https://fhir.example/r4,\n    'https://sandbox.example/r4']\n  registration: https://reg.example/\n",
    )
    .expect("connectors");
    let bin = dir.join("bin");
    let asked = dir.join("asked");
    fhir_curl(&bin, &asked);
    let out = run(&[dir.to_str().expect("utf-8 path")], Some(&bin));
    assert_eq!(
        std::fs::read_to_string(asked).expect("curl calls"),
        "https://fhir.example/r4/metadata\nhttps://reg.example/\nhttps://sandbox.example/r4/metadata\n"
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn ipv6_hosts_keep_their_bracket_in_citations_and_fhir_flow_lists() {
    let tree = tempfile::tempdir().expect("tempdir");
    let dir = tree.path();
    std::fs::write(
        dir.join("connectors.yaml"),
        "acme:\n  servers: [\n    'https://[2001:db8::1]:8443/r4',\n    'https://[2001:db8::2]']\n  registration: https://reg.example/\n",
    )
    .expect("connectors");
    std::fs::write(dir.join("sources.md"), "Source: <https://[2001:db8::3]/source>\n").expect("sources");
    let dir_arg = dir.to_str().expect("utf-8 path");
    let listed = run(&["--list", dir_arg], None);
    assert!(listed.status.success(), "{}", String::from_utf8_lossy(&listed.stderr));
    let bin = dir.join("bin");
    let asked = dir.join("asked");
    fhir_curl(&bin, &asked);
    run(&[dir_arg], Some(&bin));
    assert_eq!(
        (
            std::str::from_utf8(&listed.stdout).expect("listed links"),
            std::fs::read_to_string(asked).expect("curl calls").as_str(),
        ),
        (
            "https://[2001:db8::1]:8443/r4\nhttps://[2001:db8::2]\nhttps://[2001:db8::3]/source\nhttps://reg.example/\n",
            "https://[2001:db8::1]:8443/r4/metadata\nhttps://[2001:db8::2]/metadata\nhttps://[2001:db8::3]/source\nhttps://reg.example/\n",
        ),
    );
}

#[test]
fn a_flow_list_on_the_line_after_servers_is_checked_at_its_metadata() {
    let tree = tempfile::tempdir().expect("tempdir");
    let dir = tree.path();
    std::fs::write(
        dir.join("connectors.yaml"),
        "acme:\n  servers:\n    # production\n    [https://fhir.example/r4]\n  registration: https://reg.example/\n",
    )
    .expect("connectors");
    let bin = dir.join("bin");
    let asked = dir.join("asked");
    fhir_curl(&bin, &asked);
    let out = run(&[dir.to_str().expect("utf-8 path")], Some(&bin));
    assert_eq!(
        std::fs::read_to_string(asked).expect("curl calls"),
        "https://fhir.example/r4/metadata\nhttps://reg.example/\n"
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn a_fhir_base_list_ends_at_the_file_boundary() {
    let tree = tempfile::tempdir().expect("tempdir");
    let first = tree.path().join("first");
    let second = tree.path().join("second");
    for dir in [&first, &second] {
        std::fs::create_dir(dir).expect("fixture directory");
    }
    std::fs::write(first.join("connectors.yaml"), "servers:\n  - https://fhir.example/r4\n").expect("first connectors");
    std::fs::write(second.join("connectors.yaml"), "  - https://reg.example/\n").expect("second connectors");
    let bin = tree.path().join("bin");
    let asked = tree.path().join("asked");
    fhir_curl(&bin, &asked);
    let out = run(
        &[
            first.to_str().expect("utf-8 path"),
            second.to_str().expect("utf-8 path"),
        ],
        Some(&bin),
    );
    assert_eq!(
        std::fs::read_to_string(asked).expect("curl calls"),
        "https://fhir.example/r4/metadata\nhttps://reg.example/\n"
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
}
