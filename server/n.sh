set -uo pipefail; . ./lib.sh
for x in a_record_that_moved_before the_last_release_does_not what_an_older_app_told a_line_that_shows_again a_different_change_after a_change_that_nobody_saw a_line_of_an_older_app what_an_older_app_told_counts a_new_record_after a_new_record_of_another a_record_that_an_older_app_had a_record_that_moves_to a_record_of_a_finding_without the_last_release_does_not_say_that; do
t -p ownhealth-genome --test clinvar -- --nocapture $x 2>&1 | grep -E "LOOK|^test |panicked|left:|right:|^error|-->|with|without" | cut -c1-700 || rc=1; done
t -p ownhealth-ops --test backup_minor_rule -- a_restore_keeps_the_state 2>&1 | grep -E "^test |panicked|left:|right:|^error|-->" | cut -c1-700 || rc=1
t -p ownhealth --test clinvar_upgrade 2>&1 | grep -E "^test |panicked|left:|right:|^error|-->" | cut -c1-700 || rc=1
exit $rc
