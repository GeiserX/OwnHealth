set -euo pipefail
G=crates/ownhealth-genome/src/findings.rs; D=crates/ownhealth-rules/src/drugs.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
cargo clippy --workspace --all-targets --locked -- -D warnings || rc=1
t -p ownhealth-api --test drug_check_pgx_conflict --test drug_check_hla --test genome --test genome_site_flag || rc=1
t -p ownhealth-mcp --test drug_check_hla --test genome_site_flag || rc=1
t -p ownhealth-genome --lib --test findings || rc=1
t -p ownhealth-rules || rc=1
echo "=== GREEN rc=$rc"
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; git checkout -q -- "$G" "$D"; }
one(){ python3 - "$@" <<'P'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
P
git diff --stat; }
one $G 'every_result(other, eligible)' 'every_result(other, eligible).into_iter().fold(Vec::new(), |mut v: Vec<FindingRow>, r| { if !v.iter().any(|o| o.fact_id == r.fact_id) { v.push(r); } v })'
red "api, one result per gene" "cyp2c19_disagreement_shows_both_results_in_either_import_order cyp2d6_activity_score_disagreement_shows_both_results_in_either_import_order a_disagreement_beside_an_hla_marker_quotes_only_the_result_that_changes_the_dose" -p ownhealth-api --test drug_check_pgx_conflict
one $G 'every_result(other, eligible)' 'every_result(other, eligible).into_iter().fold(Vec::new(), |mut v: Vec<FindingRow>, r| { if !v.iter().any(|o| o.fact_id == r.fact_id) { v.push(r); } v })'
red "mcp, one result per gene" "an_agent_and_the_page_agree_when_pgx_files_disagree" -p ownhealth-mcp --test drug_check_hla
one $D '!(pgx_disagree.contains(gene) && is_standard_dosing(&pack, gene, f))' '!(pgx_disagree.contains(gene) && is_standard_dosing(&pack, gene, f) && gene.is_empty())'
red "api, usual-dose text quoted" "cyp2c19_disagreement_shows_both_results_in_either_import_order cyp2d6_activity_score_disagreement_shows_both_results_in_either_import_order a_disagreement_beside_an_hla_marker_quotes_only_the_result_that_changes_the_dose" -p ownhealth-api --test drug_check_pgx_conflict
one $D 'results.first().is_some_and(|(_, f)| is_standard_dosing(&pack, gene, f))' 'results.first().is_some_and(|(_, f)| is_standard_dosing(&pack, gene, f) && gene.is_empty())'
one $D 'same_result(gene, o, &f)' '(pgx_result_key(gene, o) == pgx_result_key(gene, &f) || (gene.is_empty() && same_result(gene, o, &f)))'
red "api, agreeing results" "two_results_with_the_usual_dose_are_not_a_disagreement a_phenotype_without_a_score_agrees_with_the_same_phenotype" -p ownhealth-api --test drug_check_pgx_conflict
one $G 'filter(|r| r.fact_id == winner.fact_id && visible(r))' 'filter(|r| r.fact_id == winner.fact_id)'
one $G 'flat_map(|g| dedupe_with(g, visible))' 'flat_map(dedupe)'
red "api, withheld results" "withheld_pgx_result_does_not_show_or_trigger_disagreement" -p ownhealth-api --test drug_check_pgx_conflict
echo "=== RESULT rc=$rc"; exit $rc
