set -uo pipefail; . ./lib.sh
M5=a_different_change_after_a_finding_shows_again_is_told_once
LCK=$X/ownhealth-core/src/review_locks.rs
gred "a later change gets no alert of its own" $LCK $M5 "later release 0" 'and g.release_to = $3 and d.status' "and \$3 <> '' and d.status"
gred "the class at another variant counts" $CLN $M5 "later release 2" 'let own =
            |place: &Site| group.is_empty()' 'let own =
            |place: &Site| !group.is_empty() || group.is_empty()'
M6=a_change_that_nobody_saw_has_an_open_alert_when_the_finding_shows_again
HID='let alerted = self.is_current && alerts('
gred "a change of a hidden finding has no alert" $CLN $M6 "step " "$HID" 'let alerted = self.is_current && !minor_gated && alerts('
M7=a_restore_keeps_the_state_of_each_alert_of_a_hidden_finding
WDR=$X/ownhealth-genome/src/withdrawal.rs
one $CLN "$HID" 'let alerted = self.is_current && !minor_gated && alerts('
red "after a restore the unseen change has no alert" $M7 "old app false: shows again" -p ownhealth-ops --test backup_minor_rule -- $M7 --exact
one $WDR 'name_restored(&mut tx, "").await?;' "sqlx::query(\"update review_item set status = 'open' where kind = 'genome_reinterpretation'\").execute(&mut *tx).await?; name_restored(&mut tx, \"\").await?;"
red "after a restore a dismissed alert is open" $M7 "dismissed true, old app false: shows again" -p ownhealth-ops --test backup_minor_rule -- $M7 --exact
M8=a_line_of_an_older_app_goes_with_its_finding
gred "a hidden finding keeps the line" $WDR $M8 "the guardian after step 2" 'or not (gn.sensitive or gn.adult_onset or gn.carrier)' 'or gn.fact_id is not null'
exit $rc
