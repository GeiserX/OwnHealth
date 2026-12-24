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
one $G '    if !about_a_medicine(&row.category,' '    if row.category == "none" && !about_a_medicine(&row.category,'
red "418 a disease marker reads stale" $D $H -p ownhealth-genome --test genome_screen
one $M '["marker", "present"]' '["present"]'
red "418 the short answer names no marker" the_short_answer_names_the_marker_of_every_hla_row an_agent_reads_stale_the_prs_code_and_the_chip_ppv_note -p ownhealth-mcp --test genome_screen
one $S '                    src.push(&r["guidance_src"]);
' ''
red "574 a marker row leaves out the source of its drugs" summary::tests::a_positive_marker_cites_every_file_whose_drugs_it_prints summary::tests::a_genome_row_cites_the_source_of_the_drugs_it_prints -p ownhealth-rules --lib -- cites_
echo "=== RESULT rc=$rc"; exit $rc
