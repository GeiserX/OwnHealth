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
A="-p ownhealth-api --test drug_check_hla"; O=a_newer_text_for_another_result_hides_no_older_text; M=no_text_for_the_result_is_said_to_be_missing; Y=a_phenytoin_text_fits_the_score
one $G 'by_score.or(winner.phenotype.as_deref())' 'by_score.filter(|_| false).or(winner.phenotype.as_deref())'
red "590 phenytoin without the score" "$Y" $A
one $G 'if !visible(g)' 'if (!visible(g) && false)'
red "590 a hidden file lends" "$M" $A
one $G '.find(|r| r.id == winner.id);' '.find(|r| r.id == winner.id && r.fact_id.is_empty());'
red "590 a text moves to the result of another file" "a_text_stays_with_the_result_of_its_own_file" $A
one $G 'pgx_result::label_fits(gene, b.phenotype.as_deref(), a.phenotype.as_deref().unwrap_or_default())' '!gene.is_empty() && a.phenotype.as_deref().unwrap_or_default().to_lowercase() == b.phenotype.as_deref().unwrap_or_default().to_lowercase()'
red "590 another spelling of the result" "another_spelling_of_the_result_hides_no_older_text" $A
echo "=== RESULT rc=$rc"; exit $rc
