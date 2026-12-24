set -euo pipefail
rc=0
G=crates/ownhealth-genome/src/findings.rs; D=crates/ownhealth-rules/src/drugs.rs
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
F="-p ownhealth-genome --test findings -- two_ a_marker_named"
B=two_equal_files_are_settled_everywhere_but_in_the_hash_of_a_backup; H=a_tie_between_two_files_never_hides_a_result_that_shows
one $G '.min_by_key(|&i| group[i].file_key())' '.max_by_key(|&i| group[i].imported_at)'
red "596 the list takes the newest of two equal files" $B $H $F
one $G '                && r.shown_to() == winner.shown_to()' ''
red "596 a tie hides a result" $H $B $F
one $G 'dedupe_with(stored, may_quote, quotable, false)' 'dedupe_with(stored, may_quote, quotable, true)'
red "596 the hash of a backup moves" $B $H $F
one $D '            row["sample_id"].as_str(),
' ''
red "596 the drug check takes a random source" of_two_equal_hla_files_the_first_sample_id_answers "" -p ownhealth-rules --test drug_check -- hla
echo "=== RESULT rc=$rc"; exit $rc
