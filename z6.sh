set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
sed -i "s/WITHOUT_CALLS_GOES_ON: bool = false/WITHOUT_CALLS_GOES_ON: bool = true/" crates/ownhealth-genome/src/clinvar_older.rs; cargo test --locked --no-fail-fast -p ownhealth-genome --test clinvar > /tmp/a.log 2>&1; a=$?
grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A2 /tmp/a.log | cut -c1-600; exit $a
