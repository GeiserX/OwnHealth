set -euo pipefail
# which existing tests notice when the shared walk stops at the named version (proposals and held rows use it too)
f=crates/ownhealth-core/src/lifecycle.rs
test "$(grep -c 'where supersedes = v.id offset 0' $f)" = 1
sed -i 's/where supersedes = v.id offset 0/where supersedes = v.id and false offset 0/' $f
cargo test --locked --no-fail-fast -p ownhealth-normalize -p ownhealth-mcp || true
cargo test --locked --no-fail-fast -p ownhealth-ops --test export_sensitive || true
