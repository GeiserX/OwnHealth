set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; rustup component add rustfmt >/dev/null 2>&1; cargo fmt --all --check | head -40; [ ${PIPESTATUS[0]} = 0 ] || exit 1
cargo clippy --locked -p ownhealth-genome --all-targets -- -D warnings > /tmp/clip.log 2>&1 && echo "=== CLIPPY ok" || { tail -150 /tmp/clip.log; exit 1; }
cargo test --locked --no-fail-fast -p ownhealth-genome --test clinvar_older > /tmp/a.log 2>&1; a=$?; grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A2 /tmp/a.log | cut -c1-600; exit $a
