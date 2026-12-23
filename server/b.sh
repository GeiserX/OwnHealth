set -euo pipefail
G=crates/ownhealth-genome/src/findings.rs; D=crates/ownhealth-rules/src/drugs.rs; P=crates/ownhealth-genome/src/pgx_result.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
t -p ownhealth-api --test drug_check_pgx_conflict --test drug_check_hla --test genome --test genome_site_flag || rc=1
t -p ownhealth-mcp --test drug_check_hla --test genome_site_flag || rc=1
t -p ownhealth-genome --lib --test findings || rc=1
t -p ownhealth-rules || rc=1
echo "=== GREEN rc=$rc"
[ "$rc" = 0 ] || exit 1
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; }
back(){ git checkout -q -- "$G" "$D" "$P"; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
A="-p ownhealth-api --test drug_check_pgx_conflict"
one $G 'every_result(other, eligible, rank)' 'every_result(other, eligible, rank).into_iter().fold(Vec::new(), |mut v: Vec<FindingRow>, r| { if !v.iter().any(|o| o.fact_id == r.fact_id) { v.push(r); } v })'
red "api, one result per gene" "two_results_with_the_same_text_both_show two_results_that_change_the_dose_are_both_quoted_in_one_order cyp2c19_disagreement_shows_both_results_in_either_import_order a_missing_score_does_not_hide_two_results_that_differ" $A
red "mcp, one result per gene" "an_agent_and_the_page_agree_when_pgx_files_disagree an_agent_and_the_page_agree_when_two_results_lead_to_one_text" -p ownhealth-mcp --test drug_check_hla
back
one $D '!usual_for_all(kind, r.get("population"))' 'differing.values().all(|&at| is_standard_dosing(&pack, &findings[at].0, &Person::of(&findings[at].1))) && !usual_for_all(kind, r.get("population"))'
red "usual-dose text judged by the gene's result" "a_usual_dose_text_is_held_back_whatever_result_it_is_for an_unread_result_of_one_gene_does_not_bring_the_usual_text_back a_disagreement_beside_an_hla_marker_quotes_only_the_result_that_changes_the_dose" $A
back
one $D '.max_by_key(|f| confidence_rank(f))' '.min_by_key(|f| confidence_rank(f))'
one $D 'let converted = reading.iter().any(|at| functional.contains_key(at));' 'let converted = pgx_disagree.is_empty() && reading.iter().any(|at| functional.contains_key(at));'
one $D 'if waits.contains(at) {' 'if waits.contains(at) && gene.is_empty() {'
one $D 'pgx_disagree.contains(**g) && read.contains_key(**g)' 'pgx_disagree.contains(**g)'
red "confidence, inhibitor, the file's own text, marker text" "a_text_over_two_disputed_genes_carries_the_lower_confidence an_inhibitor_is_applied_to_each_result the_files_own_text_for_a_normal_result_is_held_back a_marker_text_without_the_disputed_gene_carries_no_confidence_of_it" $A
back
python3 - <<'Q'
import re
p='crates/ownhealth-genome/src/findings.rs'; s=open(p).read()
s,n=re.subn(r'r\.fact_id == winner\.fact_id && visible\(r\) && called\(r\)','r.fact_id == winner.fact_id && called(r)',s); assert n==1
a='flat_map(|g| dedupe_with(g, visible, rank))'; assert s.count(a)==1; s=s.replace(a,'flat_map(|g| dedupe_with(g, |_| true, rank))'); open(p,'w').write(s)
Q
red "withheld results" "withheld_pgx_result_does_not_show_or_trigger_disagreement" $A
back
one $P '|| score_says_other(self, other)' ''
one $P '|| score_says_other(other, self)' ''
one $D 'held_dpwg.insert(*at);' 'held.insert(*at); held_dpwg.insert(*at);'
red "contradicting score, no CPIC text" "a_score_that_stands_for_another_phenotype_is_a_different_result no_note_compares_cpic_texts_where_there_are_none" $A
back
one $P '.any(|(i, a)| results[i + 1..].iter().any(|b| a.differs(b)))' '.any(|(i, a)| i == 0 && results[1..].iter().any(|b| a.differs(b)))'
red "a missing value hides a difference" "pgx_result::tests::a_missing_value_hides_no_difference_and_shows_no_agreement" -p ownhealth-genome --lib
back
one $G '"pgx" | "hla")
            && withheld_reason(r, gate).is_none()' '"pgx" | "hla")'
red "drug check without the gate, answers" "a_hidden_positive_does_not_change_a_visible_negative_or_its_warning review_3_withheld_rows_do_not_suppress_or_leak_into_visible_answer a_withheld_winner_withholds_the_gene" -p ownhealth-api --test drug_check_hla --test drug_check_pgx_conflict
red "drug check without the gate, rows" "a_withheld_positive_changes_none_of_the_marker_pairs" -p ownhealth-genome --test findings
git checkout -q -- $G
red2(){ red "$@"; back; }
FT="-p ownhealth-genome --test findings"; AT="-p ownhealth-api --test drug_check_hla"
one $G 'own && crate::hla_positive_by_phenotype(' 'false && crate::hla_positive_by_phenotype('
red2 "1 own text of a row named by its phenotype" "a_phenotype_that_names_one_marker_keeps_its_own_guidance" $FT
one $G 'own && crate::hla_positive_by_phenotype(' 'crate::hla_positive_by_phenotype('
red2 "1 control, borrows from another row" "a_marker_named_only_by_the_phenotype_borrows_and_lends_nothing" $FT
one $G 'guidance_row(r, &hits,' 'guidance_row(r, &[r],'
red2 "2 newest text" "the_newest_matching_text_is_quoted_whichever_file_answers" $AT
one $G '    rows.retain(eligible);' ''
red2 "2 control, a hidden row lends" "the_newest_matching_text_is_quoted_whichever_file_answers" $AT
one $D 'ownhealth_genome::hla_label_fits(marker, positive, Some(p))' '{ let _ = (marker, positive); norm_value(gene, Some(p)) == norm_value(gene, phenotype) }'
red2 "3 bare result" "a_bare_result_in_the_files_text_counts_for_its_own_marker" $AT
one $D 'ownhealth_genome::hla_label_fits(marker, positive, Some(p))' 'ownhealth_genome::hla_label_fits(marker, positive, None)'
red2 "3 control, any label fits" "a_bare_result_in_the_files_text_counts_for_its_own_marker" $AT
echo "=== RESULT rc=$rc"; exit $rc
