set -uo pipefail; . ./lib.sh
t -p ownhealth-genome; rc=$?; echo "=== RESULT rc=$rc"; exit $rc
