"""Apply one mutation to a clean tree. Each replacement must match exactly once."""
import sys
M = {'602-one-query-each': [('server/crates/ownhealth-genome/src/clinvar.rs', '        .filter(|i| !i.ref_id.is_some_and(|event| other.contains(&event)))\n', '        .filter(|i| i.ref_id.is_none() && !other.contains(&i.id))\n')], '602-skip-every-adult': [('server/crates/ownhealth-genome/src/clinvar.rs', '        out.extend(told_otherwise);\n', '        out.extend(told_otherwise.into_iter().filter(Uuid::is_nil));\n')], '602-all-as-raised': [('server/crates/ownhealth-genome/src/clinvar.rs', '        .filter(|i| !i.ref_id.is_some_and(|event| other.contains(&event)))\n', '        .filter(|i| !i.ref_id.is_some_and(|event| other.contains(&event) && event.is_nil()))\n')]}
for f, a, b in M[sys.argv[1]]:
    s = open(f).read()
    assert s.count(a) == 1, (f, a, s.count(a))
    open(f, "w").write(s.replace(a, b))
