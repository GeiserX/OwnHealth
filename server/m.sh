set -uo pipefail; . ./lib.sh
one $CLN '(alone || !e.kept_back),' '(alone || (!e.kept_back && e.release_to != "2026-10-02")),'
t -p ownhealth-genome --test clinvar -- --nocapture look_at_a_change_told_before_a_restore 2>&1 | grep -E "LOOK|^test |panicked|error" | cut -c1-600; rc=${PIPESTATUS[0]}; echo "=== RESULT rc=$rc"; exit 0
