//! Every MCP tool in the registry has a declared visibility policy
//! (`ownhealth_core::visibility::surfaces`).

use ownhealth_core::visibility::surfaces::{self, Transport};
use ownhealth_mcp::tools::REGISTRY;

fn served() -> Vec<String> {
    REGISTRY.iter().map(|t| format!("mcp tool {}", t.name)).collect()
}

#[test]
fn every_mcp_tool_has_a_declared_visibility_policy() {
    if let Err(problems) = surfaces::audit(Transport::McpTool, served()) {
        panic!("visibility policy registry is out of date:\n{}", problems.join("\n"));
    }
}

#[test]
fn a_new_tool_without_a_policy_fails_the_check() {
    let mut found = served();
    found.push("mcp tool brand_new_tool".into());
    let problems = surfaces::audit(Transport::McpTool, found).expect_err("an undeclared tool must fail");
    assert!(
        problems
            .iter()
            .any(|p| p.starts_with("mcp tool brand_new_tool: no declared"))
    );
}
