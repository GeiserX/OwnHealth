set -uo pipefail; . ./lib.sh
t -p ownhealth-api --test genome_minor_rule --test genome_events; rc=$?; echo "=== RESULT rc=$rc"; exit $rc
