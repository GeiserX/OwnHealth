set -euo pipefail
rc=0
T="-p ownhealth-api --test drug_check_hla"
red(){ what=$1; want=$2; pass=$3; n=0; cargo test --locked --no-fail-fast $T -- phenytoin > /tmp/red.log 2>&1 || n=$?
  cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1
  for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done
  for w in $pass; do grep -q "^test $w \.\.\. ok" /tmp/red.log || { echo "CONTROL NOT GREEN $w"; rc=1; }; done
  git checkout -q -- crates; }
sed -i 's/raw\["other_guidance"\]/raw["no_other_guidance"]/' crates/ownhealth-rules/src/drugs.rs
[ "$(git diff --numstat -- crates | cut -f1)" = 1 ]
git diff -- crates
red "595 only the chosen file reaches the check" \
 "without_the_marker_a_newer_unlabelled_phenytoin_text_hides_no_labelled_one for_a_score_alone_a_newer_labelled_phenytoin_text_hides_no_unlabelled_one for_a_contradiction_a_newer_unlabelled_phenytoin_text_hides_no_labelled_one a_newer_marker_text_that_the_phenytoin_check_refuses_hides_no_accepted_one" \
 "with_the_marker_and_a_phenotype_a_newer_unlabelled_phenytoin_text_is_quoted no_text_that_the_phenytoin_check_accepts_is_quoted_from_no_file"
echo "=== RESULT rc=$rc"; exit $rc
