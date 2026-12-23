set -euo pipefail
G=crates/ownhealth-genome/src/findings.rs; P=crates/ownhealth-genome/src/pgx_result.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
t -p ownhealth-api --test drug_check_hla --test drug_check_pgx_conflict || rc=1
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; git checkout -q -- $G $P; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
A="-p ownhealth-api --test drug_check_hla"; O=a_newer_text_for_another_result_hides_no_older_text; M=no_text_for_the_result_is_said_to_be_missing; Y=a_phenytoin_text_fits_the_score
one $G 'let fitting = |e: &Value| if label_fits(winner, e) { rank_entry(e) } else { 0 };' 'let fitting = |e: &Value| if label_fits(winner, e) { rank_entry(e) } else { rank_entry(e) };'
red "590 the label does not count" "$O $Y" $A
one $G 'if label_fits(r, g) { rank(g) } else { 0 }' 'if label_fits(r, g) { rank(g) } else { rank(g) }'
red "590 the label does not count for a marker in the drug check" "$O" $A
one $G 'return marker_result(winner).is_none_or(|(m, positive)| crate::hla_label_fits(&m, positive, Some(label)));' 'return marker_result(winner).is_none_or(|(m, positive)| crate::hla_label_fits(&m, positive, Some(label)) || true);'
red "590 the label does not count for a marker at all" "$O" $A
one $P 'bare(gene, Some(label)) == bare(gene, phenotype)' 'Some(label) == phenotype || (gene.is_empty() && bare(gene, Some(label)).is_none())'
red "590 another spelling is another result" "$O" $A
one $G 'by_score.or(winner.phenotype.as_deref())' 'by_score.filter(|_| false).or(winner.phenotype.as_deref())'
red "590 phenytoin without the score" "$Y" $A
one $G 'if !visible(g)' 'if (!visible(g) && false)'
red "590 a hidden file lends" "$M" $A
echo "=== RESULT rc=$rc"; exit $rc
