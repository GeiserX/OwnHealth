set -euo pipefail
rc=0
echo "=== 1. green"
cargo clippy --workspace --all-targets --locked -- -D warnings || rc=1
cargo test --locked --no-fail-fast -p ownhealth-mcp || rc=1
cargo test --locked --no-fail-fast -p ownhealth-ops --test backup --test backup_minor_rule || rc=1
echo "=== RESULT rc=$rc"; exit $rc
