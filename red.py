"""Apply one mutation to a clean tree. Each replacement must match exactly once."""
import sys
M = {'620-names': [('server/crates/ownhealth-api/src/routes/documents.rs', '    .bind(opens)\n    .fetch_all', '    .bind(true)\n    .fetch_all')], '620-none': [('server/crates/ownhealth-api/src/routes/documents.rs', '    .bind(opens)\n    .fetch_all', '    .bind(false)\n    .fetch_all')]}
for f, a, b in M[sys.argv[1]]:
    s = open(f).read()
    assert s.count(a) == 1, (f, a, s.count(a))
    open(f, "w").write(s.replace(a, b))
