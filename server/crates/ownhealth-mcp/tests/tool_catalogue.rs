//! The access screen and the tool guide name every tool the server registers. The screen reads its
//! list from ui/src/routes/mcp-access/mcp-tools.json, which this test compares with the registry
//! (`OWNHEALTH_BLESS=1` writes it again); the guide has a place for every tool in its Tools section.

use std::path::PathBuf;

use ownhealth_mcp::tools::REGISTRY;
use serde_json::json;

fn repo(path: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..").join(path)
}

#[test]
fn the_access_screen_lists_every_registered_tool_with_its_scopes() -> anyhow::Result<()> {
    let tools: Vec<_> = REGISTRY
        .iter()
        .map(|s| json!({"name": s.name, "any": s.any_scope, "all": s.all_scopes}))
        .collect();
    let want = serde_json::to_string_pretty(&tools)? + "\n";
    let path = repo("ui/src/routes/mcp-access/mcp-tools.json");
    if std::env::var_os("OWNHEALTH_BLESS").is_some() {
        std::fs::write(&path, &want)?;
    }
    let got = std::fs::read_to_string(&path)?;
    assert_eq!(
        got, want,
        "mcp-tools.json differs from the registry: run this test with OWNHEALTH_BLESS=1"
    );
    Ok(())
}

#[test]
fn the_guide_has_a_place_for_every_registered_tool() -> anyhow::Result<()> {
    let guide = std::fs::read_to_string(repo("docs/mcp-tools.md"))?;
    let tools = guide
        .split_once("\n## Tools\n")
        .and_then(|(_, rest)| rest.split_once("\n## Errors\n"))
        .map(|(tools, _)| tools)
        .ok_or_else(|| anyhow::anyhow!("the guide has no Tools section"))?;
    // the import tools share one section; every other tool has its own heading
    let imports = tools
        .split_once("\n### Reviewed document imports\n")
        .map(|(_, rest)| rest.split_once("\n### ").map_or(rest, |(section, _)| section))
        .unwrap_or_default();
    let missing: Vec<&str> = REGISTRY
        .iter()
        .map(|s| s.name)
        .filter(|name| !tools.contains(&format!("\n### {name}\n")) && !imports.contains(&format!("`{name}`")))
        .collect();
    assert!(
        missing.is_empty(),
        "tools with no place in docs/mcp-tools.md: {missing:?}"
    );
    Ok(())
}
