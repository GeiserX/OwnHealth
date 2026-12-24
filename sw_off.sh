set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
cargo test --locked --no-fail-fast -p ownhealth-genome --test clinvar > /tmp/a.log 2>&1; grep -E "^test .*FAILED|^error|test result" /tmp/a.log; grep -E "panicked|left:|right:" -A1 /tmp/a.log | cut -c1-500; grep -q "test result" /tmp/a.log
