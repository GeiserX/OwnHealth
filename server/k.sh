set -uo pipefail; . ./lib.sh
M=a_line_that_was_told_stays_for_the_finding_that_shows; ING=$X/ownhealth-genome/src/ingest.rs
cargo clippy --locked -p ownhealth-genome --all-targets -- -D warnings > /tmp/clip.log 2>&1 || { grep -E "^(error|warning)|-->" /tmp/clip.log | head -20; rc=1; }; echo "=== CLIPPY rc=$rc"
green -p ownhealth-genome --test clinvar -- $M --exact
S=$(at $CT $M 'assert_eq!(withheld, stays.is_none()'); 
gred "the line goes with the finding" $CLN $M "$S" 'if raised.is_empty() {' 'if raised.len() < 9 {'
gred "a line of the genome file stays for any finding" $CLN $M "$S" '.filter(|s| s.plp || !first)' '.filter(|s| s.plp || !first || s.stars != Some(-1))'
gred "a line stays for a finding of another variant" $CLN $M "$S" 'p.key == s.key && p.alleles == s.alleles)' 'p.key.0 == s.key.0 && p.alleles == s.alleles)'
gred "the stars of the other finding stay" $CLN $M "$(at $CT $M 'assert_eq!(now["stars"]')" 'now["stars"] = json!(heir.stars);' 'now["class"] = json!("plp");'
t -p ownhealth-genome --test clinvar -- a_line a_change || rc=1
t -p ownhealth-ops --test backup_minor_rule || rc=1
exit $rc
