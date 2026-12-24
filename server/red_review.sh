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
G=crates/ownhealth-genome/src/findings.rs; I=crates/ownhealth-genome/src/lib.rs; L=crates/ownhealth-rules/src/glance.rs; S=crates/ownhealth-rules/src/summary.rs; A=crates/ownhealth-api/src/routes/genome/pgx.rs
P="a_hidden_positive_leaves_no_trace"; T="-p ownhealth-api --test hla_marker_views"; D=a_positive_marker_about_a_disease_is_no_drug_result
one $I '(call.positive && rows.iter().any(for_a_drug))' '(call.positive || rows.iter().any(for_a_drug))'
red "418 a disease marker is a chip and a summary row" $D "$P the_grid_shows_a_positive_marker" $T
one $A ' && for_a_drug(f))' ')'
red "418 the audit names the file of a disease marker" $D "$P the_grid_shows_a_positive_marker" $T
one $L '            markers.extend(other);' '            if markers.is_empty() { markers.extend(other); }'
red "574 a badge drops the enzyme beside a marker" a_badge_shows_every_result_of_its_medicine "$P the_medication_badge_shows_a_positive_marker" $T
one $L '                            srcs.extend(hla_negatives(hla_rows, gene, &marker).map(|r| &r["src"]));
' ''
red "574 a badge leaves out the file that disagrees" the_medication_badge_shows_a_positive_marker "$P the_doctor_summary_shows_a_positive_marker" $T
one $S '            src.extend(hla_negatives(hla, &gene_of(marker), marker).map(|r| &r["src"]));
' ''
red "574 the summary leaves out the file that disagrees" the_doctor_summary_shows_a_positive_marker "$P the_medication_badge_shows_a_positive_marker" $T
one $G 'marker_result(winner).or_else(named)' 'marker_result(winner).or_else(|| named().filter(|_| false))'
red "596 a file that contradicts itself wins a tie" a_file_that_contradicts_itself_wins_no_tie two_equal_files_name_one_file_everywhere -p ownhealth-api --test drug_check_hla -- file
one $G '                && marker_result(r).as_ref() == Some(&result)' '                && marker_result(r).is_some_and(|(m, _)| m == result.0)'
red "596 a contradiction gives way to a negative" a_file_that_contradicts_itself_wins_no_tie two_equal_files_name_one_file_everywhere -p ownhealth-api --test drug_check_hla -- file
echo "=== RESULT rc=$rc"; exit $rc
