set -euo pipefail
# the source rule judges a withdrawal at the exact time again
f=crates/ownhealth-mcp/src/tools/mod.rs
test "$(grep -c 'return ownhealth_genome::findings::as_of_bound(Some(self.as_of.day));' $f)" = 1
sed -i 's/return ownhealth_genome::findings::as_of_bound(Some(self.as_of.day));/return self.as_of.at_utc();/' $f
out=$(mktemp)
if cargo test --locked --no-fail-fast -p ownhealth-mcp --test drug_check_hla --test genome_withdrawal >"$out" 2>&1; then cat "$out"; echo "the red run passed"; exit 1; fi
cat "$out"
for t in a_result_restored_the_same_day_is_whole_in_the_drug_check the_status_flags_and_the_state_hash_tell_of_the_same_genome; do
  grep -q "^test $t ... FAILED" "$out" || { echo "$t did not fail"; exit 1; }
done
test "$(grep -c '^test .* FAILED$' "$out")" = 2
grep -q 'sentence, row and source' "$out"
grep -q '(true, false, false)' "$out"
grep -q 'the hash and the flag of one moment' "$out"
for t in a_result_withdrawn_for_good_leaves_the_answer_of_a_person_without_it a_file_imported_later_that_day_is_whole_in_the_drug_check a_withdrawal_of_today_counts_at_once a_read_as_of_before_the_withdrawal_still_cites_the_finding; do
  grep -q "^test $t ... ok" "$out" || { echo "control $t did not pass"; exit 1; }
done
echo "red as intended"
