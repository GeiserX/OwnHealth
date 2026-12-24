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
P="a_hidden_positive_leaves_no_trace"; T="-p ownhealth-api --test hla_marker_views"
one $G '    let positives = crate::hla_positives(&found.hla_rows);' '    let positives: Vec<(String, crate::HlaCall)> = Vec::new();'
red "574 the grid reads one row for each fact" the_grid_shows_a_positive_marker "$P the_medication_badge_shows_a_positive_marker" $T
one $L 'gene.filter(|g| g.starts_with("HLA-")) {' 'gene.filter(|g| g.starts_with("HLA-none-")) {'
red "574 the badge reads one row for each gene" the_medication_badge_shows_a_positive_marker "$P the_grid_shows_a_positive_marker" $T
one $S '    let hla = crate::genome::hla_rows(findings);' '    let hla: &[Value] = &[];'
red "574 the summary reads one row for each fact" the_doctor_summary_shows_a_positive_marker "$P the_grid_shows_a_positive_marker" $T
one $A '        .chain(hla_srcs)
' ''
red "574 the audit leaves out the file of a marker" the_grid_shows_a_positive_marker "$P the_doctor_summary_shows_a_positive_marker" $T
one $A '        .chain(hla_srcs)' '        .chain(found.hla_rows.iter().map(|r| &r["src"]))'
red "589 the audit names a file that gives nothing" the_list_names_the_source_of_the_guidance a_text_from_another_file_names_that_file -p ownhealth-api --test drug_check_hla -- names_
echo "=== RESULT rc=$rc"; exit $rc
