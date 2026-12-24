"""Apply one mutation to a clean tree. Each replacement must match exactly once."""
import sys
M = {'530-agent-answer': [('server/crates/ownhealth-mcp/src/tools/mod.rs', 'Fail::Core(e @ Error::SchemaNewer(_)) => {', 'Fail::Core(e @ Error::SchemaNewer(_)) if e.to_string().is_empty() => {')]}
for f, a, b in M[sys.argv[1]]:
    s = open(f).read()
    assert s.count(a) == 1, (f, a, s.count(a))
    open(f, "w").write(s.replace(a, b))
