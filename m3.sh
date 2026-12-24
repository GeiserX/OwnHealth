set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; . ../lib.sh; set +e
W=$X/ownhealth-genome/src/withdrawal.rs; H="-p ownhealth-api --test genome_minor_rule --"; G="-p ownhealth-genome --test clinvar_older --"
T1=an_older_line_without_a_place_is_hidden_and_comes_back_as_it_was; T2=an_older_line_comes_back_the_same_whatever_is_kept_back_since; T3=an_older_line_of_a_finding_that_is_now_kept_back_is_not_read; T4=an_older_line_gets_its_finding_from_the_release_that_brought_it
one $CLN '    } else {
        other
    }' '    } else {
        format!("({other} or not {})", crate::withdrawal::supported_sql(event))
    }'
red "hidden from the person too" $T1 "the person of age reads the line" $H $T1 --exact
N='!s.kept_back() && s.names(c, &place));'
one $CLN "$N" '!s.kept_back() && s.names(c, &place) && s.fact_id.is_empty());'; red "it does not come back" $T1 "the older line comes back" $H $T1 --exact
one $CLN "$N" 's.names(c, &place));'; red "a finding that is kept back names it" $T2 "the older line, second finding true" $H $T2 --exact
one $CLN 'out.push((line, json!({})));' 'drop((line, json!({})));'; red "raised for the other finding" $T2 "the older line, second finding true" $H $T2 --exact
one $CLN 'or {} or not {supported})' 'or {} or not ({supported} or {event}.pos is null))'; red "an older line without a place" $T3 "the older line" $H $T3 --exact
one $W ' and exists (select 1 from genome_event_reader gd where gd.event_id = {event}.id)' ''; red "a place of a later release" $T4 "the older line, moved to the finding" $G $T4 --exact
exit $rc
