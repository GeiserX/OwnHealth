set -euo pipefail
R=crates/ownhealth-api/src/routes/genome.rs; G=crates/ownhealth-genome/src/findings.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
cargo clippy --workspace --all-targets --locked -- -D warnings || rc=1
t -p ownhealth-genome --test findings || rc=1
t -p ownhealth-api --test genome_grid --test genome --test genome_minor_rule --test genome_site_flag || rc=1
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
red(){ n=0; t -p ownhealth-api --test genome_grid > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $1 rc=$n"
  [ "$n" = 101 ] && grep -q '^test a_locked_finding_counts_once_however_many_sources_hold_it \.\.\. FAILED' /tmp/red.log || { echo "NOT RED"; rc=1; }; git checkout -q -- $R $G; }
python3 - $R <<'Q'
import sys
p=sys.argv[1]; s=open(p).read()
a='''        for (category, gene) in &found.locked {
            locked_rows.push(json!({"category": category, "gene": gene}));
        }
'''
b='''        for r in ownhealth_genome::findings::visible_rows(&mut tx, perm.profile.id, None).await? {
            if r.status == "current" && withheld_reason(&r, &gate) == Some("sensitive") {
                locked_rows.push(json!({"category": r.category, "gene": r.gene}));
            }
        }
'''
assert s.count(a)==1; open(p,'w').write(s.replace(a,b))
Q
red "one row per file again"
python3 - $G <<'Q'
import sys
p=sys.argv[1]; s=open(p).read(); a='            result.locked.push((r.category, r.gene));\n'
assert s.count(a)==1; open(p,'w').write(s.replace(a,''))
Q
red "the merged line taken out"
echo "=== RESULT rc=$rc"; exit $rc
