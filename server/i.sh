set -uo pipefail; . ./lib.sh
T6=the_current_class_is_never_the_one_of_another_row
gred "a finding gets the class of the other row" $CLN $T6 "minor false" '.filter(|r| !r.conflicting || r.site().is_some_and(|site| cited.contains(&site)));' '.filter(|r| !r.conflicting || r.site().is_some());'
gred "rows that agree count as different" $CLN $T6 "minor false" '.any(|r| !same_significance(&r.significance, &kept.significance) || r.stars != kept.stars);' '.any(|r| !r.significance.is_empty());'
T7=a_change_told_of_another_variant_is_not_the_one_of_a_finding
gred "the number alone counts" $CLN $T7 "$(at $CT $T7 'short(&[up("2026-10-01"), up("2026-10-03")])')" 'None => !alone && !e.kept_back && group.iter().any(|s| e.at_variant_of(s)),' 'None => !alone && !e.kept_back && group.iter().any(|s| e.at_variant_of(s) || !group.is_empty()),'
one $CLN 'let frozen = prev_frozen.get(&c.variation_id);' 'let frozen = prev_frozen.get(&c.variation_id).filter(|_| !apart.rebuild);'
T8=a_restore_loses_no_alert_of_a_gene_that_alerts_on_any_change
red "the waiting class of all is lost in a restore" $T8 "$(at $OT $T8 'assert_eq!(alerts, 1')" -p ownhealth-ops --test backup_minor_rule -- $T8 --exact
exit $rc
