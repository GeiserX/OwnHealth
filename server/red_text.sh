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
A="-p ownhealth-api --test drug_check_hla -- without_a_marker two_equal"
C=a_result_without_a_marker_takes_no_text_for_another_result
one $G '        return marker_result(winner).is_some_and(|m| marker_result(source) == Some(m));' '        return match marker_result(winner) {
            Some(m) => marker_result(source) == Some(m),
            None => own && crate::hla_positive_by_phenotype(winner.gene.as_deref().unwrap_or_default(), &winner.fact.0["value"], winner.call_state.as_deref(), winner.phenotype.as_deref(), winner.diplotype.as_deref()).is_some(),
        };'
one $G '        .map(|marker| (marker, true))' '        .map(|marker| (marker, true)).filter(|_| false)'
red "596 a result without a marker reads its own file only" a_result_without_a_marker_shares_the_text_for_its_marker "$C" $A
one $G 'o.src_id == r.src_id, Reverse(o.file_key())' 'o.src_id == r.src_id, o.imported_at'
red "596 the drug check takes the newest of two equal texts" two_equal_texts_come_from_one_file_everywhere "$C" $A
echo "=== RESULT rc=$rc"; exit $rc
