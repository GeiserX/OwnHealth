set -uo pipefail; . ./lib.sh
M1=a_record_that_moved_before_an_upgrade_without_places_is_told_on_the_same_day
gred "a change of no finding counts as one" $CLN $M1 "without the hidden finding" '!self.of_no_finding && self.place()' 'self.place()'
M2=the_last_release_does_not_say_whether_a_new_record_moved
gred "a change without a place never counts" $CLN $M2 "$(at $CT $M2 'assert_eq!(in_short(read), short(&[told])')" 'self.place().is_none_or(|p|' 'self.place().is_some_and(|p|'
M3=what_an_older_app_told_waits_when_the_next_release_omits_the_record
gred "what was told does not wait" $CLN $M3 "$(at $CT $M3 'assert_eq!(in_short(read), short(&told)')" 'in told.filter_map(|e| Some((e.variation_id, e.row()?))) {' 'in told.filter_map(|e| Some((e.variation_id, e.row()?))).take(0) {'
M4=a_line_that_shows_again_keeps_its_date_and_the_state_of_its_alert
WDR=$X/ownhealth-genome/src/withdrawal.rs
gred "a restore opens the alert again" $WDR $M4 'step 3' 'name_restored(&mut tx, "").await?;' "sqlx::query(\"update review_item set status = 'open' where kind = 'genome_reinterpretation'\").execute(&mut *tx).await?; name_restored(&mut tx, \"\").await?;"
M9=what_an_older_app_told_counts_for_a_finding_restored_before_the_upgrade
gred "a restored finding loses what was told" $CLN $M9 "$(at $CT $M9 'assert_eq!(in_short(read), short(&told)')" 'let restored = self.rebuild &&' 'let restored = false && self.rebuild &&'
exit $rc
