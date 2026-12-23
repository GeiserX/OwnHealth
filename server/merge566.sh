set -euo pipefail
F=crates/ownhealth-genome/src/findings.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green: clippy, the HLA drug check tests and the site flag guards"
cargo clippy --workspace --all-targets --locked -- -D warnings || rc=1
t -p ownhealth-genome --lib --test findings || rc=1
t -p ownhealth-rules --test drug_check --test parity || rc=1
t -p ownhealth-api --test drug_check_hla --test genome --test genome_site_flag || rc=1
t -p ownhealth-mcp --test drug_check_hla --test genome_site_flag || rc=1
echo "=== GREEN rc=$rc"
echo "=== 2. red: the drug check looks only at the sensitive tag again"
python3 - "$F" <<'P'
import sys
p=sys.argv[1]; s=open(p).read(); i=s.index('pub fn drug_rows('); a='withheld_reason(r, gate).is_none()'
j=s.index(a,i); assert j-i<400; open(p,'w').write(s[:j]+'gate.surface.is_empty() && !r.sensitive'+s[j+len(a):])
P
git diff -- "$F"
red(){ n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $* rc=$n"; [ "$n" = 101 ] && grep -q 'panicked at crates/.*/tests/' /tmp/red.log && grep -q 'test result: FAILED. 0 passed; 1 failed' /tmp/red.log || rc=1; }
red -p ownhealth-api --test genome_site_flag the_drug_check_has_no_result_for_a_childs_carrier_state
red -p ownhealth-mcp --test genome_site_flag the_drug_check_does_not_tell_a_childs_carrier_state
red -p ownhealth-genome --test findings a_withheld_positive_changes_none_of_the_marker_pairs
red -p ownhealth-genome --test findings a_childs_withheld_row_supplies_no_quote
echo "=== RESULT rc=$rc"; exit $rc
