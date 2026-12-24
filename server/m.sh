set -uo pipefail; . ./lib.sh
t -p ownhealth-genome --test clinvar -- --nocapture look_at_a_record_that_moves 2>&1 | grep -E "MAIN|^test |panicked|^error|-->" | cut -c1-600
