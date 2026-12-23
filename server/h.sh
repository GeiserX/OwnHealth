set -euo pipefail
G=crates/ownhealth-genome/src/findings.rs; P=crates/ownhealth-genome/src/pgx_result.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
true
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; git checkout -q -- $G $P; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
A="-p ownhealth-api --test drug_check_hla"; O=a_newer_text_for_another_result_hides_no_older_text; M=no_text_for_the_result_is_said_to_be_missing; Y=a_phenytoin_text_fits_the_score; S=a_text_of_another_file_needs_the_same_score
one $G 'by_score.or(winner.phenotype.as_deref())' 'by_score.filter(|_| false).or(winner.phenotype.as_deref())'
red "590 phenytoin without the score" "$Y" $A
one $G 'if !visible(g)' 'if (!visible(g) && false)'
red "590 a hidden file lends" "$M $S" $A
echo "=== RESULT rc=$rc"; exit $rc
