set -uo pipefail; . ./lib.sh
t -p ownhealth-genome --test clinvar -- --nocapture two_rules_on_the_same_changes look_at_a_change_told_before_a_restore 2>&1 | grep -E "SHAPE|LOOK|^test |panicked|^ +\"|error" | cut -c1-600; rc=${PIPESTATUS[0]}; echo "=== RESULT rc=$rc"; exit $rc
