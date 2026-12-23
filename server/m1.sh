set -euo pipefail
G=crates/ownhealth-genome/src/findings.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
cargo clippy -p ownhealth-mcp --all-targets --locked -- -D warnings || rc=1
t -p ownhealth-mcp --test drug_check_hla || rc=1
t -p ownhealth-api --test drug_check_hla --test drug_check_pgx_conflict || rc=1
t -p ownhealth-genome --test findings || rc=1
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
one $G '"pgx" | "hla")
            && withheld_reason(r, gate).is_none()' '"pgx" | "hla")'
red "drug check without the gate, answers" "a_hidden_positive_does_not_change_a_visible_negative_or_its_warning review_3_withheld_rows_do_not_suppress_or_leak_into_visible_answer a_withheld_winner_withholds_the_gene" -p ownhealth-api --test drug_check_hla --test drug_check_pgx_conflict
red "drug check without the gate, rows" "a_withheld_positive_changes_none_of_the_marker_pairs" -p ownhealth-genome --test findings
git checkout -q -- $G
one $G 'every_result(other, eligible)' 'every_result(other, eligible).into_iter().fold(Vec::new(), |mut v: Vec<FindingRow>, r| { if !v.iter().any(|o| o.fact_id == r.fact_id) { v.push(r); } v })'
red "page and tool, one result per gene" "an_agent_and_the_page_agree_when_pgx_files_disagree an_agent_and_the_page_agree_when_two_results_lead_to_one_text" -p ownhealth-mcp --test drug_check_hla
git checkout -q -- $G
echo "=== RESULT rc=$rc"; exit $rc
