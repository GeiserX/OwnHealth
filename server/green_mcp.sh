set -euo pipefail
cargo test --locked --no-fail-fast -p ownhealth-mcp --test tools --test access --test minimal_leaks --test budget --test key_order --test mcp_v2_records --test mcp_v2_family_policy
