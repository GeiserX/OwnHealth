set -euo pipefail
cargo test --locked --no-fail-fast -p ownhealth-mcp --test drug_check_hla
