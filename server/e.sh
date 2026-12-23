set -euo pipefail
G=crates/ownhealth-genome/src/findings.rs; P=crates/ownhealth-genome/src/pgx_result.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
t -p ownhealth-api --test drug_check_hla || rc=1
cargo clippy --locked -p ownhealth-api --test drug_check_hla -- -D warnings || rc=1
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; git checkout -q -- $G $P; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
A="-p ownhealth-api --test drug_check_hla"; O=a_newer_text_for_another_result_hides_no_older_text; M=no_text_for_the_result_is_said_to_be_missing; Y=a_phenytoin_text_fits_the_score; S=a_text_of_another_file_needs_the_same_score
one $G '&& from.same_score(&to)' '&& (from.same_score(&to) || true)'
red "590 a file without a score lends or takes a text" "a_result_without_a_score_takes_no_text_written_for_one $S" $A
one $G '&& !from.differs(&to)' '&& (!from.differs(&to) || true)'
red "590 another genotype" "$S" $A
both(){ one $G '&& from.same_score(&to)' '&& (from.same_score(&to) || true)'; one $G '&& !from.differs(&to)' '&& (!from.differs(&to) || true)'; }
both
red "590 another score, drug check, list and gene boxes" "a_text_stays_with_the_result_of_its_own_file the_gene_boxes_name_the_source_of_the_guidance $S" $A
both
red "590 another score, genome crate" "scope_same_phenotype_takes_newer_guidance_only_with_the_same_score" -p ownhealth-genome --test findings
one $G 'Some(m) => marker_result(source) == Some(m),' 'Some(m) => marker_result(source) == Some(m) && !pgx_result_of(source).differs(&pgx_result_of(winner)),'
red "590 another allele beside the marker" "a_newer_text_for_another_result_hides_no_older_text" $A
one $G 'let fitting = |e: &Value| if label_fits(winner, e) { rank_entry(e) } else { 0 };' 'let fitting = |e: &Value| if label_fits(winner, e) { rank_entry(e) } else { rank_entry(e) };'
red "590 the list does not look at the label of a marker" "a_newer_text_for_another_result_hides_no_older_text" $A
echo "=== RESULT rc=$rc"; exit $rc
