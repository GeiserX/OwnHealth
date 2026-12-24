set -euo pipefail
cargo test --locked --no-fail-fast -p ownhealth-core -p ownhealth-normalize
