set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; rc=0
for x in "-p ownhealth --test clinvar_upgrade" "-p ownhealth-ops --test backup_minor_rule --test export_sensitive --test upgrade_fixtures --test upgrade_ranges" "-p ownhealth-mcp"; do
cargo test --locked --no-fail-fast $x > /tmp/a.log 2>&1 || rc=1; echo "=== $x"; grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A3 /tmp/a.log | cut -c1-900; done; exit $rc
