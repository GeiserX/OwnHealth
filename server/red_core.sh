set -euo pipefail
rc=0
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
}
# red <what> <tests that must fail> <tests that must pass> <cargo test arguments>
red(){ what=$1; want=$2; pass=$3; shift 3; echo "=== $what"; git diff -- crates; n=0
  cargo test --locked --no-fail-fast "$@" > /tmp/red.log 2>&1 || n=$?
  cat /tmp/red.log; echo "=== RED $what rc=$n"; [ "$n" = 101 ] || rc=1
  for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done
  for w in $pass; do grep -q "^test $w \.\.\. ok" /tmp/red.log || { echo "CONTROL NOT GREEN $w"; rc=1; }; done
  git checkout -q -- crates; }
G=crates/ownhealth-genome/src/findings.rs; M=crates/ownhealth-mcp/src/tools/genome.rs; S=crates/ownhealth-rules/src/summary.rs
D=an_hla_result_about_a_disease_is_no_pharmacogene_call; H=a_hidden_result_tells_neither_its_marker_nor_its_variant
one $G '        .filter(|f| for_a_drug(f))
' ''
red "418 a disease marker gets a drug box" $D $H -p ownhealth-genome --test genome_screen
one $G '    if !is_drug_result(row) {' '    if row.category != "pgx" && row.category != "hla" {'
red "418 a disease marker reads stale" $D $H -p ownhealth-genome --test genome_screen
one $M '["marker", "present"]' '["present"]'
red "418 the short answer names no marker" the_short_answer_names_the_marker_of_every_hla_row an_agent_reads_stale_the_prs_code_and_the_chip_ppv_note -p ownhealth-mcp --test genome_screen
one $S '                    src.push(&r["guidance_src"]);
' ''
red "574 a marker row leaves out the source of its drugs" summary::tests::a_positive_marker_cites_every_file_whose_drugs_it_prints summary::tests::a_genome_row_cites_the_source_of_the_drugs_it_prints -p ownhealth-rules --lib -- cites_
one $S 'for r in std::iter::once(f).chain(others) {' 'let _ = others; for r in hla.iter().filter(|r| says(r, marker)) {'
red "596 a marker row does not start with the file that answers" summary::tests::a_positive_marker_cites_every_file_whose_drugs_it_prints summary::tests::a_genome_row_cites_the_source_of_the_drugs_it_prints -p ownhealth-rules --lib -- cites_
one $M ' && !text("gene").starts_with("HLA-")' ''
red "418 the short answer names no marker of a pgx row" the_short_answer_names_the_marker_of_every_hla_row an_agent_reads_stale_the_prs_code_and_the_chip_ppv_note -p ownhealth-mcp --test genome_screen
one $M '(!named.is_empty()).then_some(Value::Object(named))' 'Some(Value::Object(named))'
red "418 a row without a marker has an empty value" the_short_answer_names_the_marker_of_every_hla_row an_agent_reads_stale_the_prs_code_and_the_chip_ppv_note -p ownhealth-mcp --test genome_screen
one $G '        let drug_result = is_drug_result(&r);' '        let drug_result = r.category == "pgx" || r.category == "hla";'
red "418 a hidden disease marker is a withheld drug call" a_disease_marker_is_no_withheld_call_and_no_call the_grid_names_a_withheld_gene_only_for_a_hidden_pgx_call -p ownhealth-genome --test genome_screen
I=crates/ownhealth-genome/src/lib.rs
F="-p ownhealth-genome --test findings -- two_ tie a_marker_named"
B=two_equal_files_are_settled_everywhere_but_in_the_hash_of_a_backup; H=settling_a_tie_hides_no_result_that_showed
one $G '.min_by_key(|&i| (contradicts_itself(&group[i]), group[i].file_key()))' '.max_by_key(|&i| group[i].imported_at)'
red "596 the list takes the newest of two equal files" $B $H $F
one $G '                && r.shown_to() == winner.shown_to()' ''
red "596 a tie hides a result" $H $B $F
one $G 'dedupe_with(stored, may_quote, quotable, false)' 'dedupe_with(stored, may_quote, quotable, true)'
red "596 the hash of a backup moves" $B $H $F
K=a_file_kept_back_from_a_guardian_takes_no_part_in_a_tie; F2="-p ownhealth-genome --test findings -- two_ guardian"
one $G " && withheld_reason(r, gate) != Some(\"minor\"));" ");"
red "596 a file kept back from a guardian takes part in a tie" $K $B $F2
one $G 'matches!(r.category.as_str(), "pgx" | "hla") && may_quote(r))' 'matches!(r.category.as_str(), "pgx" | "hla") && ids.contains(&r.dataset_id))'
red "574 a file kept back from a guardian decides a marker" $K $B $F2
one $I 'let key = (!positive, rank, sample, row["src"].as_str(), id);' 'let _ = sample; let key = (!positive, rank, row["src"].as_str(), id);'
red "596 the marker rule takes a random source" marker_tests::of_two_equal_rows_the_first_sample_id_answers marker_tests::an_hla_marker_is_found_absent_or_not_known -p ownhealth-genome --lib -- hla first_sample
one $I 'let key = (!positive, rank, sample, row["src"].as_str(), id);' 'let _ = sample; let key = (!positive, rank, row["src"].as_str(), id);'
red "596 the drug check takes a random source" of_two_equal_hla_files_the_first_sample_id_answers "" -p ownhealth-rules --test drug_check -- hla
echo "=== RESULT rc=$rc"; exit $rc
