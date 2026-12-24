set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; rc=0; T=$(cd crates/ownhealth-genome/tests; ls *.rs | sed 's/.rs$//' | grep -v '^clinvar$' | sed 's/^/--test /' | tr '\n' ' ')
run(){ echo "=== $1"; shift; cargo test --locked --no-fail-fast -p ownhealth-genome "$@" > /tmp/a.log 2>&1 || rc=1; grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A3 /tmp/a.log | cut -c1-900; }
run "as it is, all but the pins" --lib $T
sed -i "s/WITHOUT_CALLS_GOES_ON: bool = false/WITHOUT_CALLS_GOES_ON: bool = true/" crates/ownhealth-genome/src/clinvar_older.rs; git diff --stat
run "the pins, going on without calls" --test clinvar; exit $rc
