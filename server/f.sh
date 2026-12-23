set -euo pipefail
rc=0
cargo clippy --workspace --all-targets --locked -- -D warnings || rc=1
echo "=== CLIPPY rc=$rc"
cargo test --locked --no-fail-fast -p ownhealth-genome -p ownhealth-rules || rc=1
cargo test --locked --no-fail-fast -p ownhealth-api --test summary --test genome --test genome_grid --test genome_site_flag --test genome_minor_rule || rc=1
echo "=== RESULT rc=$rc"; exit $rc
