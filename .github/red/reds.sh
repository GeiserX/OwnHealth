#!/usr/bin/env bash
# Each fix taken out alone: the named test must compile and fail.
set -uo pipefail
bad=0
red() { # patch, test binary, filter
  echo "::group::RED $1 $2 $3"
  git apply --verbose "../.proof/.github/red/$1.patch" || { echo "RESULT $1 $3: PATCH FAILED"; bad=1; return; }
  if ! cargo test --locked -p ownhealth-mcp --test "$2" --no-run; then echo "RESULT $1 $3: DOES NOT COMPILE"; bad=1
  elif cargo test --locked --no-fail-fast -p ownhealth-mcp --test "$2" -- $3; then echo "RESULT $1 $3: STILL PASSES"; bad=1
  else echo "RESULT $1 $3: fails without the fix"; fi
  git apply -R "../.proof/.github/red/$1.patch"
  echo "::endgroup::"
}
cd "$GITHUB_WORKSPACE/server"
red select-first one_state samples_move
red cutoff-late call_steps on_no_page
red no-usage-lock call_steps rest_of_the_budget
red no-snapshot one_state it_did_not_list
red first-access call_steps access_
red older-replaces call_steps an_older_state
red no-read-audit call_steps fails_inside
exit $bad
