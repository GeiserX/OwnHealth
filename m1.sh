set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; rustup component add rustfmt >/dev/null 2>&1; cargo fmt --all --check | head -40; [ ${PIPESTATUS[0]} = 0 ] || exit 1
cargo clippy --locked --workspace --all-targets -- -D warnings > /tmp/clip.log 2>&1 && echo "=== CLIPPY ok" || { tail -150 /tmp/clip.log; exit 1; }
