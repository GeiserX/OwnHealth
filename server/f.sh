set -uo pipefail; . ./lib.sh
t -p ownhealth-mcp; rc=$?; echo "=== RESULT rc=$rc"; exit $rc
