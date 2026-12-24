set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
cargo clippy --locked -p ownhealth-genome --all-targets -- -D warnings > /tmp/clip.log 2>&1; c=$?
[ $c = 0 ] && echo "=== CLIPPY ok" || tail -230 /tmp/clip.log; exit $c
