set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; rustup component add rustfmt >/dev/null 2>&1; cargo fmt --all --check | head -60; f=${PIPESTATUS[0]}
cargo clippy --locked --workspace --all-targets -- -D warnings > /tmp/clip.log 2>&1 && echo "=== CLIPPY ok" || { grep -E "^(error|warning)" -A12 /tmp/clip.log | head -150; exit 1; }; exit $f
