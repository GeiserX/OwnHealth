set -uo pipefail; . ./lib.sh
t -p ownhealth; rc=$?; echo "=== RESULT rc=$rc"; exit $rc
