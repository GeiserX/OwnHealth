set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
cargo test --locked --no-fail-fast -p ownhealth-api --test genome_events --test genome > /tmp/a.log 2>&1; a=$?; grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A3 /tmp/a.log | cut -c1-900
exit $a
