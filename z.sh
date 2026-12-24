set -uo pipefail; cd server; . ../lib.sh; set +e
cargo clippy --locked -p ownhealth-genome --all-targets -- -D warnings > /tmp/clip.log 2>&1; c=$?; [ $c = 0 ] || { grep -E "^(error|warning)" -A7 /tmp/clip.log | head -120; exit 1; }; echo "=== CLIPPY ok"
cargo test --locked --no-fail-fast -p ownhealth-genome --test clinvar --test clinvar_fetch > /tmp/a.log 2>&1; a=$?
grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A1 /tmp/a.log | cut -c1-500; exit $a
