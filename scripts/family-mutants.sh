#!/usr/bin/env bash
# Positive controls for shared relatives from files (docs/design/shared-ancestor-sources.md 10.6).
#
# OWNHEALTH_MUTANT swaps in one broken part. A mutant counts as caught only when a run under it
# ended with a test result for both family test targets, the database canary passed in both (the
# test `mutant_canary_database_answers` does the setup every family test does), and one of the
# tests named for that mutant below failed. A failed build, a database that is down, or a runner
# that dies before the tests run catches nothing: the job fails. Both targets must also pass with
# no mutant, before and after the mutant runs.
#
# Run from server/. FAMILY_MUTANTS overrides the mutant list (for example "M0", a fake mutant that
# breaks nothing, which must make this script fail).
set -uo pipefail

declare -A EXPECTED=(
  [M1]="a_moved_file_stops_feeding_its_old_profile"
  [M2]="two_patients_of_one_source_keep_two_relatives a_tagged_relative_from_a_file_becomes_one_shared_ancestor a_rank_change_alone_puts_a_field_on_offer"
  [M3]="versions_wait_for_review_and_keep_their_first_rank a_choice_follows_the_copy_of_a_standalone_file a_rank_change_alone_puts_a_field_on_offer an_old_history_token_never_admits_a_late_commit"
  [M4]="versions_wait_for_review_and_keep_their_first_rank deleting_the_first_accepter_keeps_each_versions_first_rank"
  [M5]="a_stale_target_never_makes_a_second_ancestor"
  [M6]="deleting_the_first_accepter_keeps_each_versions_first_rank"
  [M7]="versions_wait_for_review_and_keep_their_first_rank"
  [M8]="an_old_history_token_never_admits_a_late_commit"
  [M9]="a_choice_follows_the_copy_of_a_standalone_file"
  [M10]="a_rank_change_alone_puts_a_field_on_offer"
)
MUTANTS=${FAMILY_MUTANTS:-"M1 M2 M3 M4 M5 M6 M7 M8 M9 M10"}
LOGS=${FAMILY_MUTANT_LOGS:-${TMPDIR:-/tmp}/family-mutants}
mkdir -p "$LOGS"

# Both targets run every time, whatever the first one did; the output holds one "test result" line
# per target that ran its tests.
suites() {
  cargo test --locked -p ownhealth-ingest-structured --test shared_family --no-fail-fast "$@"
  local a=$?
  cargo test --locked -p ownhealth-api --test family_fhir --no-fail-fast "$@"
  local b=$?
  return $((a > b ? a : b))
}

results() { grep -cE '^test result: ' "$1"; }
canaries() { grep -cE '^test ([a-z0-9_]+::)*mutant_canary_database_answers \.\.\. ok$' "$1"; }
passed() { grep -E '^test result: ' "$1" | sed -E 's/.* ([0-9]+) passed.*/\1/' | awk '{s += $1} END {print s + 0}'; }
failed_tests() { grep -E '^test .* FAILED$' "$1" | awk '{print $2}' | sort -u; }

baseline() {
  local log="$LOGS/$1.log"
  if ! suites > "$log" 2>&1; then
    echo "::error::The family tests fail with no mutant ($1); see $log"
    tail -n 40 "$log"
    exit 1
  fi
  if [ "$(results "$log")" -ne 2 ]; then
    echo "::error::The family tests did not both run with no mutant ($1)"
    exit 1
  fi
  if [ "$(canaries "$log")" -ne 2 ]; then
    echo "::error::The database canary did not pass in both family targets with no mutant ($1)"
    exit 1
  fi
  echo "no mutant ($1): $(passed "$log") passed"
}

suites --no-run > "$LOGS/build.log" 2>&1 || {
  echo "::error::The family tests do not build"
  tail -n 40 "$LOGS/build.log"
  exit 1
}
baseline before

survived=()
for m in $MUTANTS; do
  log="$LOGS/$m.log"
  OWNHEALTH_MUTANT=$m suites > "$log" 2>&1
  code=$?
  ran=$(results "$log")
  ok=$(passed "$log")
  canary=$(canaries "$log")
  failed=$(failed_tests "$log")
  named=""
  for t in ${EXPECTED[$m]:-}; do
    if grep -qxE "([a-z0-9_]+::)*$t" <<< "$failed"; then
      named="$named $t"
    fi
  done
  if [ "$code" -ne 0 ] && [ "$ran" -eq 2 ] && [ "$canary" -eq 2 ] && [ -n "$named" ]; then
    echo "$m caught by:$named"
  else
    echo "$m not caught: exit $code, $ran of 2 targets ran, $canary of 2 canaries passed, $ok passed, failed: $(tr '\n' ' ' <<< "$failed")"
    survived+=("$m")
  fi
done

baseline after

if (( ${#survived[@]} )); then
  echo "::error::Mutants no family test caught: ${survived[*]}"
  exit 1
fi
