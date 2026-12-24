set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
cargo test --locked --no-fail-fast -p ownhealth-api --test genome_minor_rule > /tmp/a.log 2>&1; a=$?; grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A8 /tmp/a.log | cut -c1-3000; exit $a
