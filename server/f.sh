set -euo pipefail
rc=0; cargo clippy --locked --workspace --all-targets -- -D warnings || rc=1
echo "=== CLIPPY rc=$rc"; exit $rc
