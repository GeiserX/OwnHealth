set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; . ../lib.sh; set +e
T1=a_guardian_reads_only_a_change_that_a_finding_that_shows_supports; T2=a_change_that_only_the_raw_calls_bring_reads_like_a_hidden_one; W=$X/ownhealth-genome/src/withdrawal.rs
A='or {} or not {supported})'; 
one $CLN "$A" 'or {} or not ({supported} or true))'; red "a line of the raw calls, readers" $T2 "after release" -p ownhealth-api --test genome_minor_rule -- $T2 --exact
one $CLN "$A" 'or {} or not ({supported} or true))'; red "a line of the raw calls, history" $T1 "step" -p ownhealth-genome --test clinvar -- $T1 --exact
one $W "and gs.status in ('current', 'superseded') and not (gs.sensitive or gs.adult_onset or gs.carrier)" "and gs.status in ('current', 'superseded')"; red "a kept back finding supports, history" $T1 "step" -p ownhealth-genome --test clinvar -- $T1 --exact
one $W "and gs.status in ('current', 'superseded') and not (gs.sensitive or gs.adult_onset or gs.carrier)" "and gs.status in ('current', 'superseded')"; red "a kept back finding supports, readers" $T2 "after release" -p ownhealth-api --test genome_minor_rule -- $T2 --exact
exit $rc
