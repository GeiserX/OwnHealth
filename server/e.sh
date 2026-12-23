set -uo pipefail
echo "=== PROBE v1.0.6"; cargo test --locked --no-fail-fast -p ownhealth-api --test guidance_score_probe -- --nocapture --test-threads 1 2>&1; echo "=== PROBE v1.0.6 rc=$?"
