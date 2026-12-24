set -uo pipefail; . ./lib.sh
t -p ownhealth-genome --test clinvar -- --nocapture look_at_the_same_change 2>&1 | grep -E "LOOK|^test |panicked|left:|right:|^error|-->" | cut -c1-900 || rc=1
exit $rc
