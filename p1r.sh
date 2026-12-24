set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; . ../lib.sh; set +e
T1=a_guardian_reads_only_a_change_that_a_finding_that_shows_supports; T2=a_change_that_only_the_raw_calls_bring_reads_like_a_hidden_one; W=$X/ownhealth-genome/src/withdrawal.rs
A='or {} or not {supported})'; 
one $CLN "$A" 'or {} or not ({supported} or true))'; red "a line of the raw calls, readers" $T2 "after release" -p ownhealth-api --test genome_minor_rule -- $T2 --exact
one $CLN "$A" 'or {} or not ({supported} or true))'; red "a line of the raw calls, history" $T1 "step" -p ownhealth-genome --test clinvar -- $T1 --exact
one $W "and gs.status in ('current', 'superseded') and not (gs.sensitive or gs.adult_onset or gs.carrier)" "and gs.status in ('current', 'superseded')"; red "a kept back finding supports, history" $T1 "step" -p ownhealth-genome --test clinvar -- $T1 --exact
one $W "and gs.status in ('current', 'superseded') and not (gs.sensitive or gs.adult_onset or gs.carrier)" "and gs.status in ('current', 'superseded')"; red "a kept back finding supports, readers" $T2 "after release" -p ownhealth-api --test genome_minor_rule -- $T2 --exact
one $CLN 'and c.kept = (e.sensitive or e.adult_onset or e.carrier)' 'and c.kept'
red "a place of another row" an_older_line_gets_its_place_from_a_row_of_its_own_finding "the guardian after step 2" -p ownhealth-genome --test clinvar -- an_older_line_gets_its_place_from_a_row_of_its_own_finding --exact
one $X/ownhealth-genome/src/withdrawal.rs 'and {chrom} = {ks_chrom}), true))' 'and {chrom} = {ks_chrom}), true) or true)'
red "a line that stays behind" an_older_line_goes_with_its_own_finding_after_the_record_moved "the guardian after step 3" -p ownhealth-genome --test clinvar -- an_older_line_goes_with_its_own_finding_after_the_record_moved --exact
one $X/ownhealth-genome/src/withdrawal.rs 'and {chrom} = {ks_chrom}), true))' 'and {chrom} = {ks_chrom}), true) or true)'
red "a line that stays behind, everywhere" a_line_without_a_place_goes_with_its_own_result_everywhere "the line of age" -p ownhealth-api --test genome_minor_rule -- a_line_without_a_place_goes_with_its_own_result_everywhere --exact
one $X/ownhealth-genome/src/ingest.rs 'events.retain(|e| left.iter().all(|(line, _)| line != e));' 'events.retain(|e| left.iter().all(|(line, _)| line != e) || !left.is_empty());'
red "a line that was told stays" a_line_that_was_told_stays_for_the_finding_that_shows "assertion" -p ownhealth-genome --test clinvar -- a_line_that_was_told_stays_for_the_finding_that_shows --exact
M=../migrations/1906_clinvar_finding_baseline.sql
one $M 'drop index if exists genome_finding_variants;
create index genome_finding_variants on' 'create index if not exists genome_finding_variants on'
red "an old index stays" an_index_of_the_same_name_does_not_stay "the index after the migration" -p ownhealth-genome --test clinvar -- an_index_of_the_same_name_does_not_stay --exact; git checkout -q -- $M
T3=an_older_line_of_a_finding_that_is_now_kept_back_is_not_read
one $CLN "$A" 'or {} or not ({supported} or {event}.pos is null))'; red "an older line without a place" $T3 "the older line" -p ownhealth-api --test genome_minor_rule -- $T3 --exact
exit $rc
