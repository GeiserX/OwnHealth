set -euo pipefail
cargo test --locked --no-fail-fast -p ownhealth-mcp --test label_on_later_version
