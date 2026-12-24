set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; . ../lib.sh; set +e
O=$X/ownhealth-genome/src/clinvar_older.rs; F=$X/ownhealth-genome/src/clinvar_fetch.rs; C="-p ownhealth-genome --test clinvar_older --"
r(){ one "$2" "$5" "$6"; red "$1" "$3" "$4" $C "$3" --exact; }
W=only_the_whole_published_file_of_the_day_is_taken; S=a_dataset_with_calls_goes_on_only_if_its_rows_are_the_ones_of_the_file; U=a_dataset_waits_for_the_older_release_and_then_catches_up_once
r "any checksum" $O $W "a wrong checksum" '!= hash.to_ascii_lowercase()' '== *"no"'
r "any day" $O $W "another day inside" 'whole_release(path)? != date' 'whole_release(path)? == NaiveDate::MIN'
r "not read to the end" $O $W "a cut file that agrees" 'whole_release(path)? != date' 'crate::clinvar::release_date(path)? != date'
r "any name" $O $W "clinvar_20261012" 'of.rsplit('"'/'"').next() != Some(name.as_str())' 'of.is_empty()'
r "any build" $O $W "another build" 'return Ok(line.contains("GRCh38"));' 'return Ok(line.contains("GRCh3"));'
r "any class" $O $S "another class, places on file: true" 'c.significance == *class && ' ''
r "any gene" $O $S "another gene, places on file: true" 'c.gene == *gene && ' ''
r "a record more" $O $S "a record less, places on file: true" 'stored.len() == first.len()' 'stored.len() <= first.len()'
r "no rows" $O $S "none in the file" '!stored.is_empty()' '(!stored.is_empty() || first.is_empty())'
r "no place" $O $S "places changed, places on file: true" 'there && c.gene' '(there || !there) && c.gene'
r "no error" $F $U "nothing" 'out.error = Some(WAITS_ERROR.into());' 'out.error = None;'
r "without calls" $O a_dataset_without_calls_waits_and_holds_up_no_other "awaiting_comparison" 'const WITHOUT_CALLS_GOES_ON: bool = false;' 'const WITHOUT_CALLS_GOES_ON: bool = true;'
r "the publisher is asked" $F a_household_with_its_own_mirror_asks_the_publisher_only_for_a_checksum_it_wants "awaiting_comparison" 'None if own =>' 'None if own || !own =>'
one $CLN '.filter(|o| !cited || o.variation_id' '.filter(|o| (!cited && own.len() == 1) || o.variation_id'
red "one of two variants" a_line_that_was_told_stays_for_the_finding_that_shows "at one of two variants" -p ownhealth-genome --test clinvar -- a_line_that_was_told_stays_for_the_finding_that_shows --exact
r "the second row" $O a_record_with_two_rows_in_the_file_counts_with_its_first "the first row" 'first.entry(c.variation_id).or_insert(c);' 'first.insert(c.variation_id, c);'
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
r "the rows say why without calls" $O what_a_wait_shows_on_the_source_does_not_depend_on_a_hidden_finding "calls false" 'select ($2 or d.vcf_blob is not null) and not' 'select ($2 or d.vcf_blob is not null or exists (select 1 from clinvar_carried k where k.dataset_id = d.id and k.variation_id = 900020)) and not'
one $O 'const WITHOUT_CALLS_GOES_ON: bool = false;' 'const WITHOUT_CALLS_GOES_ON: bool = true;'
one $CLN 'and c.kept = (e.sensitive or e.adult_onset or e.carrier)' 'and c.kept'
red "a place of another row" an_older_line_gets_its_place_from_a_row_of_its_own_finding "the guardian after step 2" -p ownhealth-genome --test clinvar -- an_older_line_gets_its_place_from_a_row_of_its_own_finding --exact
one $O 'const WITHOUT_CALLS_GOES_ON: bool = false;' 'const WITHOUT_CALLS_GOES_ON: bool = true;'
one $X/ownhealth-genome/src/withdrawal.rs 'and {own_row})"' 'and ({own_row} or true))"'
red "a line that stays behind" an_older_line_goes_with_its_own_finding_after_the_record_moved "the guardian after step 3" -p ownhealth-genome --test clinvar -- an_older_line_goes_with_its_own_finding_after_the_record_moved --exact
one $X/ownhealth-genome/src/withdrawal.rs 'and {own_row})"' 'and ({own_row} or true))"'
red "a line that stays behind, everywhere" a_line_without_a_place_goes_with_its_own_result_everywhere "during the withdrawal" -p ownhealth-api --test genome_minor_rule -- a_line_without_a_place_goes_with_its_own_result_everywhere --exact
exit $rc
