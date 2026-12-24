set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; . ../lib.sh; set +e
O=$X/ownhealth-genome/src/clinvar_older.rs; F=$X/ownhealth-genome/src/clinvar_fetch.rs; C="-p ownhealth-genome --test clinvar_older --"
r(){ one "$2" "$5" "$6"; red "$1" "$3" "$4" $C "$3" --exact; }
W=only_the_whole_published_file_of_the_day_is_taken; S=a_dataset_with_calls_goes_on_only_if_its_rows_are_the_ones_of_the_file; U=a_dataset_waits_for_the_older_release_and_then_catches_up_once
API=$X/ownhealth-api/tests/genome_minor_rule.rs; G=a_dataset_that_waits_says_nothing_of_the_cause
one $CLN "clinvar_state = 'awaiting_comparison', clinvar_error = null, " "clinvar_state = 'awaiting_comparison', clinvar_error = case when exists (select 1 from clinvar_carried where dataset_id = genome_dataset.id) then 'differs' else 'empty' end, clinvar_compared = case when exists (select 1 from clinvar_carried where dataset_id = genome_dataset.id) then clinvar_compared end, "
red "a cause that shows" $G "the cause" -p ownhealth-api --test genome_minor_rule -- $G --exact
r "fetched for nothing" $O a_dataset_without_calls_waits_and_holds_up_no_other "a file that changes nothing" '($3 or d.vcf_blob is not null)' '($3 or $3 is not null)'
N=a_wait_that_no_file_ends_is_no_failed_run
r "a failed run" $F $N "no rows" 'if d.again {' 'if d.again || !d.again {'
r "queued again" $CLN $N "a pass of the scheduler queued" 'else greatest(coalesce(clinvar_checked_release, $2), $2) end where' 'else coalesce(clinvar_checked_release, clinvar_compared) end where'
r "a file for nothing" $F $N "a file for nothing" 'self.cannot > 0 && self.waiting == 0 && !self.others' 'self.cannot > 0 && self.cannot == 0'
r "the large file first" $F a_new_try_asks_for_the_older_file_first "run 1" 'if got.0.is_empty() && !left.others {' 'if got.0.is_empty() && left.cannot > 99 {'
K=a_new_try_skips_no_weekly_release_and_tells_none_twice
r "a weekly release left out" $F $K "clinvar_older.rs" 'if got.0.is_empty() && !left.others {' 'if got.0.is_empty() {'
r "the rows say why without calls" $O what_a_wait_shows_on_the_source_does_not_depend_on_a_hidden_finding "calls false" 'select ($2 or d.vcf_blob is not null) and not' 'select ($2 or d.vcf_blob is not null or exists (select 1 from clinvar_carried k where k.dataset_id = d.id and k.variation_id = 900060)) and not'
one $O 'const WITHOUT_CALLS_GOES_ON: bool = false;' 'const WITHOUT_CALLS_GOES_ON: bool = true;'
one $CLN 'and c.kept = (e.sensitive or e.adult_onset or e.carrier)' 'and c.kept'
red "a place of another row" an_older_line_gets_its_place_from_a_row_of_its_own_finding "the guardian after step 2" -p ownhealth-genome --test clinvar -- an_older_line_gets_its_place_from_a_row_of_its_own_finding --exact
one $O 'const WITHOUT_CALLS_GOES_ON: bool = false;' 'const WITHOUT_CALLS_GOES_ON: bool = true;'
one $X/ownhealth-genome/src/withdrawal.rs 'and {chrom} = {ks_chrom}), true))' 'and {chrom} = {ks_chrom}), true) or true)'
red "a line that stays behind" an_older_line_goes_with_its_own_finding_after_the_record_moved "the guardian after step 3" -p ownhealth-genome --test clinvar -- an_older_line_goes_with_its_own_finding_after_the_record_moved --exact
one $X/ownhealth-genome/src/withdrawal.rs 'and {chrom} = {ks_chrom}), true))' 'and {chrom} = {ks_chrom}), true) or true)'
red "a line that stays behind, everywhere" a_line_without_a_place_goes_with_its_own_result_everywhere "during the withdrawal" -p ownhealth-api --test genome_minor_rule -- a_line_without_a_place_goes_with_its_own_result_everywhere --exact
exit $rc
