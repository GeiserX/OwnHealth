set -euo pipefail
cargo test --locked --no-fail-fast -p ownhealth-api --test label_on_later_version --test break_glass --test records --test observations --test sensitive_scope --test core_routes --test cycle_history --test care_plans --test review
cargo test --locked --no-fail-fast -p ownhealth-ops --test export_sensitive --test export
