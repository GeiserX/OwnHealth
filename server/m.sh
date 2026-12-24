set -uo pipefail; . ./lib.sh
t -p ownhealth-genome --test clinvar -- --nocapture look_at_a_change_at_the_variant 2>&1 | grep -E "LOOK|^test |panicked|^Error|^error|-->" | cut -c1-900 || rc=1
exit $rc
