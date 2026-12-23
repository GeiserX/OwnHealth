set -euo pipefail
H=crates/ownhealth-api/src/routes/genome.rs; W=a_finding_outside_the_gene_boxes_names_the_source_of_its_guidance; rc=0
t(){ cargo test --locked --no-fail-fast -p ownhealth-api --test drug_check_hla; }
t || rc=1
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
python3 - $H <<'Q'
import sys
p=sys.argv[1]; s=open(p).read(); a='srcs.push(src.to_string());'; assert s.count(a)==1; open(p,'w').write(s.replace(a,'let _ = src;'))
Q
git diff --stat; n=0; t > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log
echo "=== RED 589 HTTP audit rc=$n"; [ "$n" = 101 ] || rc=1
grep -q "^test $W \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $W"; rc=1; }
[ "$(grep -c '^test .* \.\.\. FAILED' /tmp/red.log)" = 1 ] || { echo "MORE THAN ONE RED"; rc=1; }
echo "=== RESULT rc=$rc"; exit $rc
