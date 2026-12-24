set -uo pipefail; . ./lib.sh
T6=the_current_class_is_never_the_one_of_another_row
gred "a finding gets the class of the other row" $CLN $T6 "minor false" '.filter(|r| !r.conflicting || r.site().is_some_and(|site| cited.contains(&site)));' '.filter(|r| !r.conflicting || r.site().is_some());'
gred "rows that agree count as different" $CLN $T6 "minor false" '.any(|r| !same_significance(&r.significance, &kept.significance) || r.stars != kept.stars);' '.any(|r| !r.significance.is_empty());'
T7=a_change_told_of_another_variant_is_not_the_one_of_a_finding
gred "the number alone counts" $CLN $T7 "$(at $CT $T7 'short(&[up("2026-10-03")])')" 'None => !alone && !e.kept_back && group.iter().any(|s| e.at_variant_of(s)),' 'None => !alone && !e.kept_back && group.iter().any(|s| e.at_variant_of(s) || !group.is_empty()),'
T9=the_first_comparison_after_the_upgrade_takes_nothing_from_a_hidden_finding
one $CLN 'filter(|e| e.chrom.is_none())' 'filter(|e| e.chrom.is_none() && e.pos.is_some())'
red "an old event stays without its place" $T9 "before 1906, without places: [" -p ownhealth --test clinvar_upgrade -- $T9 --exact
one $CLN 'run.tell(c, active, baseline, frozen.is_some())' 'if apart.rebuild { None } else { run.tell(c, active, baseline, frozen.is_some()) }'
T8=a_restore_loses_no_alert_of_a_gene_that_alerts_on_any_change
red "the first comparison after a restore is silent" $T8 "$(at $OT $T8 'assert_eq!(alerts, 1')" -p ownhealth-ops --test backup_minor_rule -- $T8 --exact
exit $rc
