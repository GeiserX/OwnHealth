set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
cargo test --locked --no-fail-fast -p ownhealth-genome --test clinvar_older --test clinvar_fetch > /tmp/a.log 2>&1; a=$?
grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A2 /tmp/a.log | cut -c1-600; exit $a
