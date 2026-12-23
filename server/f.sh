set -euo pipefail
rc=0
cargo clippy --locked --workspace --all-targets -- -D warnings || rc=1
echo "=== CLIPPY rc=$rc"
cargo test --locked --no-fail-fast -p ownhealth --test summary_pdf --test wording_all || rc=1
cargo test --locked --no-fail-fast -p ownhealth-rules --test unread --test phenotype_words --test render || rc=1
cargo test --locked --no-fail-fast -p ownhealth-api --test genome_minor_rule --test shl_share --test archive_fhir_round_trip || rc=1
echo "=== RESULT rc=$rc"; exit $rc
