set -euo pipefail
rustup component add rustfmt
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
