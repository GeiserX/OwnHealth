set -uo pipefail; . ./lib.sh
t -p ownhealth-ops; rc=$?; echo "=== RESULT rc=$rc"; exit $rc
