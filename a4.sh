set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
cargo test --locked --no-fail-fast -p ownhealth-ops --test backup_minor_rule --test upgrade_fixtures -p ownhealth --test clinvar_upgrade -p ownhealth-api --test review > /tmp/a.log 2>&1; a=$?; grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A8 /tmp/a.log | cut -c1-1500; exit $a
