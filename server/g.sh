set -euo pipefail
rc=0
cargo test --locked --no-fail-fast -p ownhealth-mcp || rc=1
cargo test --locked --no-fail-fast -p ownhealth-ops --test backup --test backup_minor_rule || rc=1
cargo test --locked --no-fail-fast -p ownhealth --test summary_pdf --test wording_all || rc=1
echo "=== RESULT rc=$rc"; exit $rc
