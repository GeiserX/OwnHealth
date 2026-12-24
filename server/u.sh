set -uo pipefail; . ./lib.sh
W='assert_eq!(in_short(read), short(&told)'
A=$(at $CT after_an_upgrade "$W"); NEW='known.significance == FACTS_BASELINE && !self.may_have_had(group, vid)'
gred "a new record is compared with the genome file" $CLN a_new_record_after_an_upgrade_is_told_with_its_alert "$A" "$NEW" "vid < 0 && $NEW"
gred "a new record of another class is a downgrade" $CLN a_new_record_of_another_class_after_an_upgrade_is_no_downgrade "$A" "$NEW" "vid < 0 && $NEW"
HAD='self.frozen.contains(&vid) || self.carried.get(&vid).is_some_and(here)'
gred "every record is new after an upgrade" $CLN a_record_that_an_older_app_had_is_not_new_after_an_upgrade "$A" "$HAD" "vid < 0 && ($HAD)"
M=a_record_that_moves_to_a_finding_that_was_hidden_is_told_of_it
gred "a record at another finding can be this one" $CLN $M "$(at $CT $M "$W")" 'unplaced.filter(|vid| !places.contains_key(vid)).collect()' 'unplaced.filter(|vid| *vid > 0 || !places.contains_key(vid)).collect()'
M=a_record_of_a_finding_without_that_class_in_its_file_is_told_once
gred "what was told does not count" $CLN $M "$(at $CT $M "$W")" 'last.and_then(ToldBefore::row).unwrap_or_else(BaselineRow::facts)' 'last.and_then(ToldBefore::row).filter(|_| vid < 0).unwrap_or_else(BaselineRow::facts)'
exit $rc
