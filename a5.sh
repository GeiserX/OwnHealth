set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
cargo test --locked --no-fail-fast -p ownhealth-genome --test clinvar_older > /tmp/a.log 2>&1; a=$?; grep -E "^test |panicked|left:|right:|^error|^Error|test result" -A6 /tmp/a.log | cut -c1-1500; exit $a
