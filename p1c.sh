set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; rc=0
for x in "-p ownhealth-api --test genome_minor_rule --test genome_events --test genome"; do
cargo test --locked --no-fail-fast $x > /tmp/a.log 2>&1 || rc=1; echo "=== $x"; grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A3 /tmp/a.log | cut -c1-900; done; exit $rc
