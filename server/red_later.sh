set -euo pipefail
# a label on a later version closes nothing again
f=crates/ownhealth-core/src/lifecycle.rs
test "$(grep -c '\.filter(|v| !v.sensitivity.is_empty()' $f)" = 1
sed -i 's/\.filter(|v| !v.sensitivity.is_empty()/.filter(|v| v.named.is_nil() \&\& !v.sensitivity.is_empty()/' $f
out=$(mktemp)
if cargo test --locked --no-fail-fast -p ownhealth-core --test closed_versions >"$out" 2>&1; then echo "core passed"; exit 1; fi
if cargo test --locked --no-fail-fast -p ownhealth-mcp -p ownhealth-api --test label_on_later_version >>"$out" 2>&1; then echo "readers passed"; exit 1; fi
cat "$out"
for t in a_result_labelled_later_is_closed_until_the_label_was_taken_off a_clinical_record_labelled_later_is_closed_until_the_label_was_taken_off a_limit_counts_the_results_that_are_shown \
  list_records_hides_the_earlier_version_of_a_medicine_labelled_later list_records_hides_the_earlier_version_of_a_lab_value_labelled_later other_tools_hide_the_earlier_version_of_a_record_labelled_later \
  the_search_counts_the_earlier_version_it_hides the_export_and_the_list_show_the_same_versions a_page_of_the_list_stays_full the_browser_hides_the_earlier_version_of_a_medicine_labelled_later the_browser_hides_the_earlier_version_of_a_condition_labelled_later; do
  grep -q "^test $t ... FAILED" "$out" || { echo "$t did not fail"; exit 1; }
done
test "$(grep -c '^test .* FAILED$' "$out")" = 11
for t in the_status_of_an_earlier_day_hides_a_record_labelled_later a_labelled_lab_value_is_counted_by_the_search_and_not_by_the_list; do
  grep -q "^test $t ... ok" "$out" || { echo "control $t did not pass"; exit 1; }
done
echo "red as intended"
