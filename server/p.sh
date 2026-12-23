set -uo pipefail
cargo test --locked --no-fail-fast -p ownhealth-api --test baseline_probe -- --nocapture --test-threads 1
